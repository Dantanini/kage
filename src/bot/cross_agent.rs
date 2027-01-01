
use crate::agents::LoadedAgent;
use crate::audit::writer::{AuditEvent, AuditSink};
use crate::audit::EventType;
use crate::bot::dispatcher::{AgentDispatcher, AgentResponse, DispatchError};
use crate::bot::effort::EffortLevel;
use crate::bot::in_flight::InFlightRegistry;
use crate::kokoro::Depth;
use crate::tools::cross_domain::{self, CrossDomainError, CrossDomainRequest, CrossDomainResult};

/// One parsed `[KAGE_ASK: agent=X, q=...]` request.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AskRequest {
    /// Agent whose memory is being asked about.
    pub target_agent: String,
    /// The question the requesting agent wants answered.
    pub question: String,
}

/// How a granted ask's `content` was actually obtained. Drives both the
/// relay framing ([`format_relay`]) and the phase-3 audit trail — the
/// requester must never be told summary material is the target's own words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayVia {
    /// Phase 3 live path: the target agent itself answered on an ephemeral
    /// (never-resume / never-persist) turn.
    Live,
    /// Phase 1 material: the target's `SUMMARY` layer, from a direct
    /// [`relay_ask`] call (no live wake attempted).
    Summary,
    /// Live wake skipped — target was mid-turn; `SUMMARY` served instead.
    SummaryFallbackBusy,
    /// Live wake dispatched but failed (or answered nothing usable);
    /// `SUMMARY` served instead.
    SummaryFallbackError,
}

impl RelayVia {
    /// Stable label for the phase-3 `CrossDomain` audit event's `relay` field.
    pub fn audit_label(self) -> &'static str {
        match self {
            RelayVia::Live => "live",
            RelayVia::Summary => "summary",
            RelayVia::SummaryFallbackBusy => "summary_fallback_busy",
            RelayVia::SummaryFallbackError => "summary_fallback_error",
        }
    }
}

/// Outcome of relaying a single ask through the governed cross_domain path.
#[derive(Debug, Clone)]
pub enum RelayOutcome {
    /// Boundary passed — `content` is what the requester answers from:
    /// the target's own live answer, or its `SUMMARY` layer (see `via`).
    Answered {
        target_agent: String,
        question: String,
        content: String,
        /// Which path produced `content`.
        via: RelayVia,
    },
    /// Boundary denied/forbidden — requesting role isn't allowed on target.
    Denied {
        target_agent: String,
        question: String,
        reason: String,
    },
    /// Target agent name doesn't exist.
    UnknownAgent {
        target_agent: String,
        question: String,
    },
}

/// The canonical `[KAGE_ASK]` example marker. Kept as a single constant so the
/// teaching prose ([`ask_capability_instructions`]) and the parser tests draw
/// the exact same string — if the syntax ever drifts from what
/// [`parse_ask_line`] accepts, `taught_ask_example_parses` fails loudly.
pub const ASK_MARKER_EXAMPLE: &str = "[KAGE_ASK: agent=旅遊, q=D1 晚餐的餐廳與金額]";

/// Capability prose that teaches an agent to use the `[KAGE_ASK]` marker for a
/// governed cross-agent memory read. Shared by BOTH dispatchers (via
/// [`crate::bot::startup_context::build_memory_grounding`]) so claude- and
/// codex-backed agents are taught identically. Until this landed, the marker
/// was parsed but never taught, so the cross-agent relay had zero real uses.
pub fn ask_capability_instructions() -> String {
    format!(
        "== 跨 agent 記憶調閱（[KAGE_ASK]）==\n\
         當你需要「另一個領域 agent 才有的記憶/資料」才能回答時（例如你被問到\
         的事牽涉家庭財務、行程、寶寶等由別的 agent 掌管的領域），不要憑自己的\
         記憶猜跨領域的事——改用這個 marker 去問對應的 agent。用法：在回覆裡放\
         單獨一行：\n\
         `[KAGE_ASK: agent=<目標 agent 名>, q=<你要問的問題>]`\n\
         例如：`{ASK_MARKER_EXAMPLE}`\n\
         語法規則：`agent=` 後面接目標 agent 名稱，逗號後 `q=` 接你的問題；問題\
         裡本身可以有逗號。整行必須用 `[` 開頭、`]` 結尾。可放多個（各佔一行）。\n\
         kage 會做權限邊界檢查後，喚醒目標 agent 據其記憶回答你，再把答案接回來\
         讓你據以整合回覆（另開隔離對話；喚醒失敗時，明示改給記憶摘要）。能不能問由\
         kage 的 boundary 決定，你只管發問；若被拒，就照實告訴使用者這部分\
         需要有權限的人查詢，不要自己編造。\n\n"
    )
}

/// Parse `[KAGE_ASK: agent=<name>, q=<question>]` markers out of an agent's
/// reply. Mirrors `extract_remember_markers`: each marker consumes its whole
/// line, non-matching lines pass through unchanged, trailing blank lines are
/// trimmed from the cleaned reply.
///
/// Tolerant of spacing and optional quotes around the question, e.g.
/// - `[KAGE_ASK: agent=旅遊, q=D1 晚餐的餐廳與金額]`
/// - `[KAGE_ASK: agent=旅遊 q="D1 晚餐的餐廳與金額"]`
pub fn extract_ask_markers(text: &str) -> (String, Vec<AskRequest>) {
    let mut cleaned: Vec<&str> = Vec::new();
    let mut asks: Vec<AskRequest> = Vec::new();
    for line in text.lines() {
        if let Some(req) = parse_ask_line(line.trim()) {
            asks.push(req);
            continue;
        }
        cleaned.push(line);
    }
    while cleaned
        .last()
        .map(|l| l.trim().is_empty())
        .unwrap_or(false)
    {
        cleaned.pop();
    }
    (cleaned.join("\n"), asks)
}

/// Parse a single trimmed line into an [`AskRequest`], or `None` if it isn't a
/// well-formed `[KAGE_ASK: …]` marker (in which case the line passes through).
fn parse_ask_line(trimmed: &str) -> Option<AskRequest> {
    let inner = trimmed
        .strip_prefix("[KAGE_ASK:")?
        .strip_suffix(']')?
        .trim();
    // Split on the first "q=" so the question itself may contain commas.
    let qpos = inner.find("q=")?;
    let agent_part = &inner[..qpos];
    let question = inner[qpos + "q=".len()..]
        .trim()
        .trim_matches('"')
        .trim()
        .to_string();
    let agent_idx = agent_part.find("agent=")?;
    let target_agent = agent_part[agent_idx + "agent=".len()..]
        .trim()
        .trim_end_matches(|c: char| c == ',' || c.is_whitespace())
        .trim()
        .to_string();
    if target_agent.is_empty() || question.is_empty() {
        return None;
    }
    Some(AskRequest {
        target_agent,
        question,
    })
}

/// Phase-1 relay, retained as the fallback primitive: relay one ask through
/// the governed cross_domain path and hand back the target's `SUMMARY` layer.
/// `requester_agent` is the agent that emitted the marker (audit/provenance
/// only); `source_role` is the asking user's role and is the boundary
/// subject. Boundary check + audit are handled by
/// [`crate::tools::cross_domain::request`] — this is the single gate every
/// relay path (live or fallback) passes through.
pub fn relay_ask(
    req: &AskRequest,
    requester_agent: &str,
    source_role: &str,
    agents: &[LoadedAgent],
    audit: &dyn AuditSink,
) -> RelayOutcome {
    let cd = CrossDomainRequest {
        source_agent: requester_agent,
        source_role,
        target_agent: &req.target_agent,
        question: &req.question,
        depth: Depth::Summary,
        unrestricted: false,
    };
    match cross_domain::request(&cd, agents, audit) {
        Ok(CrossDomainResult::Granted { content, .. }) => RelayOutcome::Answered {
            target_agent: req.target_agent.clone(),
            question: req.question.clone(),
            content,
            via: RelayVia::Summary,
        },
        Ok(CrossDomainResult::Denied { reason, .. }) => RelayOutcome::Denied {
            target_agent: req.target_agent.clone(),
            question: req.question.clone(),
            reason,
        },
        Err(CrossDomainError::UnknownAgent(_)) => RelayOutcome::UnknownAgent {
            target_agent: req.target_agent.clone(),
            question: req.question.clone(),
        },
        // Read/audit errors: surface as a soft denial so the dispatch never
        // dies over a memory hiccup (e.g. a missing SUMMARY layer).
        Err(_) => RelayOutcome::Denied {
            target_agent: req.target_agent.clone(),
            question: req.question.clone(),
            reason: "讀取目標 agent 記憶時發生錯誤".to_string(),
        },
    }
}

/// The single-turn prompt a woken target answers. Framed so the target
/// (a) knows who is asking and on whose authority, (b) answers precisely
/// and only the question, and (c) emits no markers — its reply is relay
/// material, not a chat turn, so a `[KAGE_*]` in it would either leak to
/// the requester's context or (worse) look executable. Markers are also
/// stripped defensively on the way back ([`strip_kage_markers`]).
fn build_wake_prompt(requester_agent: &str, source_role: &str, question: &str) -> String {
    format!(
        "[kage 跨 agent 調閱] agent「{requester_agent}」正代表使用者（role={source_role}）\
         向你調閱：{question}\n\
         請根據你自己的記憶直接回答——精確、完整、只答被問的事。你的回答會交回\
         「{requester_agent}」整合後才回覆使用者，不會直接顯示在聊天室。\
         這是唯讀諮詢：不要修改記憶、程式或其他檔案，也不要執行寫入工具。\n\
         不要使用任何 [KAGE_*] marker，不要再向其他 agent 發問。"
    )
}

/// Strip every whole-line `[KAGE_*]` marker (ASK / REMEMBER / SCHEDULE /
/// SEND_FILE / SPLIT / …) from a woken target's answer. None of them may
/// execute from relay material: a nested `[KAGE_ASK]` would recurse, a
/// `[KAGE_REMEMBER]` would be attributed to the *requester's* repo when the
/// integrated reply is processed. Whole-line only — same convention as every
/// kage marker parser (a bracketed token mid-sentence is prose, not a marker).
fn strip_kage_markers(text: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("[KAGE_") && trimmed.ends_with(']') {
            continue;
        }
        kept.push(line);
    }
    while kept.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        kept.pop();
    }
    kept.join("\n")
}

/// Phase-3 audit trail: one `CrossDomain` event per *granted* relay recording
/// which path actually served the answer (`live` / `summary_fallback_busy` /
/// `summary_fallback_error`). Supplements — never replaces — the granted
/// event [`crate::tools::cross_domain::request`] already wrote at
/// boundary-check time: the path taken is only known after the wake attempt,
/// so it cannot live on that earlier event. Append failure is swallowed: the
/// grant itself is already on record, and a relay chain must not die over
/// telemetry.
fn audit_relay_path(
    audit: &dyn AuditSink,
    requester_agent: &str,
    source_role: &str,
    target_agent: &str,
    question: &str,
    via: RelayVia,
) {
    let _ = audit.append(&AuditEvent::now(
        EventType::CrossDomain,
        serde_json::json!({
            "kind": "kage_ask_relay",
            "phase": 3,
            "relay": via.audit_label(),
            "source_agent": requester_agent,
            "source_role": source_role,
            "target_agent": target_agent,
            "question": question,
        }),
    ));
}

/// Phase-3 relay: boundary-check the ask (unchanged Phase-1 gate, including
/// its audit), then wake the **target agent itself** on an ephemeral turn to
/// answer from its own memory. Degrades to the Phase-1 `SUMMARY` material —
/// never errors — when the isolated wake fails or times out.
///
/// Session safety: the wake uses [`AgentDispatcher::dispatch_ephemeral`] —
/// the same never-resume / never-persist entry point cron uses — so it can
/// neither pollute the target's persistent session nor collide with one;
/// the target's main topic can continue independently.
#[allow(clippy::too_many_arguments)]
pub async fn relay_ask_live(
    req: &AskRequest,
    requester_agent: &str,
    source_role: &str,
    effort: EffortLevel,
    agents: &[LoadedAgent],
    dispatcher: &dyn AgentDispatcher,
    audit: &dyn AuditSink,
    in_flight: Option<&InFlightRegistry>,
) -> RelayOutcome {
    // Gate + fallback material in one governed call: boundary check, SUMMARY
    // read, and the granted/denied audit — bit-for-bit the Phase-1 path.
    // Denied / UnknownAgent / soft-denial return here: no wake ever happens
    // for an ask the boundary did not grant.
    let (target_agent, question, summary) =
        match relay_ask(req, requester_agent, source_role, agents, audit) {
            RelayOutcome::Answered {
                target_agent,
                question,
                content,
                ..
            } => (target_agent, question, content),
            not_granted => return not_granted,
        };

    // Persistent main turns and ephemeral workers use different sessions.
    // Resource limits belong to the worker pool, not the main topic busy flag.
    let _ = in_flight;
    // relay_ask granted, so the target exists in `agents`; a miss here would
    // be a bug, but degrade instead of panicking — the summary is in hand.
    let Some(target) = agents.iter().find(|a| a.handle.name == target_agent) else {
        audit_relay_path(
            audit,
            requester_agent,
            source_role,
            &target_agent,
            &question,
            RelayVia::SummaryFallbackError,
        );
        return RelayOutcome::Answered {
            target_agent,
            question,
            content: summary,
            via: RelayVia::SummaryFallbackError,
        };
    };

    static WORKERS: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    // Bound pool waiting without cancelling an already running backend turn.
    // Active calls use their backend's native timeout/cleanup contract.
    let permit = tokio::time::timeout(
        std::time::Duration::from_secs(600),
        WORKERS
            .get_or_init(|| tokio::sync::Semaphore::new(2))
            .acquire(),
    )
    .await;
    let response = match permit {
        Ok(Ok(_permit)) => {
            let mut prompt = build_wake_prompt(requester_agent, source_role, &question);
            // Asked on behalf of a scheduled job: the answer has that job's
            // limit, and the agent has to know.
            if let Some(limit) = crate::bot::turn_control::given_limit() {
                let line = crate::bot::job_limit::prompt_line(
                    crate::bot::job_limit::Timed::Answer,
                    limit,
                    chrono::Utc::now(),
                );
                prompt.insert_str(0, &line);
            }
            dispatcher
                .dispatch_ephemeral(target, source_role, &prompt, effort)
                .await
        }
        _ => Err(DispatchError::Timeout(target_agent.clone())),
    };
    let (via, content) = match response {
        Ok(resp) => {
            let clean = strip_kage_markers(&resp.text);
            if clean.trim().is_empty() {
                // Target answered nothing usable (e.g. only markers) — the
                // summary is strictly more useful than an empty relay.
                (RelayVia::SummaryFallbackError, summary)
            } else {
                (RelayVia::Live, clean)
            }
        }
        Err(_) => (RelayVia::SummaryFallbackError, summary),
    };
    audit_relay_path(
        audit,
        requester_agent,
        source_role,
        &target_agent,
        &question,
        via,
    );
    RelayOutcome::Answered {
        target_agent,
        question,
        content,
        via,
    }
}

/// Render a [`RelayOutcome`] into the text fed back to the requesting agent.
/// The framing tracks `via` honestly: a live answer is presented as the
/// target's own words; fallback material keeps the Phase-1 "memory layer"
/// framing (plus why the wake didn't happen) so the requester never mistakes
/// a summary for the target having actually answered.
pub fn format_relay(outcome: &RelayOutcome) -> String {
    match outcome {
        RelayOutcome::Answered {
            target_agent,
            question,
            content,
            via,
        } => {
            let framing = match via {
                RelayVia::Live => format!(
                    "以下是「{target_agent}」本人根據其記憶的回答，請據此整合回覆："
                ),
                RelayVia::Summary => format!(
                    "以下是「{target_agent}」記憶（SUMMARY 層）中的相關內容，請據此回答："
                ),
                RelayVia::SummaryFallbackBusy => format!(
                    "（目標 agent 正忙，以下為其記憶摘要）\n以下是「{target_agent}」記憶（SUMMARY 層）中的相關內容，請據此回答："
                ),
                RelayVia::SummaryFallbackError => format!(
                    "（喚醒目標 agent 失敗，以下為其記憶摘要）\n以下是「{target_agent}」記憶（SUMMARY 層）中的相關內容，請據此回答："
                ),
            };
            format!(
                "【跨 agent 調閱：{target_agent}】\n你詢問：{question}\n{framing}\n\n{content}"
            )
        }
        RelayOutcome::Denied {
            target_agent,
            question,
            reason,
        } => format!(
            "【跨 agent 調閱：{target_agent}】\n你詢問「{question}」，但權限不允許（{reason}）。請告訴使用者這部分需由有權限的人查詢。"
        ),
        RelayOutcome::UnknownAgent {
            target_agent,
            question,
        } => format!(
            "【跨 agent 調閱】找不到名為「{target_agent}」的 agent（你問的是「{question}」）。請確認 agent 名稱。"
        ),
    }
}

/// Build the follow-up turn that feeds relayed cross-agent material back to
/// the requesting agent so it answers in one integrated reply. `narrative` is
/// the requester's reply with the `[KAGE_ASK]` marker(s) already stripped.
pub fn build_reintegration_prompt(narrative: &str, relays: &[String]) -> String {
    let body = relays.join("\n\n");
    let narrative = narrative.trim();
    let lead = if narrative.is_empty() {
        String::new()
    } else {
        format!("{narrative}\n\n")
    };
    format!(
        "{lead}[系統：你剛才用 [KAGE_ASK] 請求的跨 agent 資料已取得（如下）。請整合這些資料，\
         直接給使用者一個完整、自然的回答；不要再用 [KAGE_ASK]，也不要照抄整段記憶，\
         只取回答需要的部分。]\n\n{body}"
    )
}

/// If `response` carries `[KAGE_ASK]` marker(s), run the governed Phase-3
/// relay for each (wake an isolated target; summary fallback on failure), then re-dispatch the same agent once with the relayed material so
/// it folds everything into a single integrated reply. No markers → returns
/// `response` unchanged (so this is inert until agents are taught the marker).
///
/// `in_flight` is the pipeline's registry of turns in progress — it gates the
/// live wake (a mid-turn target is not barged in on). `None` disables only
/// that check, never the boundary check.
///
/// Single round only: any `[KAGE_ASK]` in the integrated reply is stripped
/// (not executed) so a second hop can't loop or leak — and the woken target's
/// own answer likewise has all `[KAGE_*]` markers stripped before relay.
///
/// On the streaming path the initial draft stays visible; the production
/// pipeline clears its delivery flag so the integrated reply is sent anew.
#[allow(clippy::too_many_arguments)]
pub async fn relay_and_reintegrate(
    response: AgentResponse,
    requester: &LoadedAgent,
    source_role: &str,
    effort: EffortLevel,
    agents: &[LoadedAgent],
    dispatcher: &dyn AgentDispatcher,
    audit: &dyn AuditSink,
    in_flight: Option<&InFlightRegistry>,
) -> Result<AgentResponse, DispatchError> {
    relay_and_reintegrate_with_context(
        response,
        requester,
        source_role,
        effort,
        agents,
        dispatcher,
        audit,
        in_flight,
        None,
        None,
    )
    .await
}

/// Context-aware production entry. The caller holds the task lock until the
/// final reviewed payload is prepared, so the restart sweeper cannot race it.
#[allow(clippy::too_many_arguments)]
pub async fn relay_and_reintegrate_with_context(
    response: AgentResponse,
    requester: &LoadedAgent,
    source_role: &str,
    effort: EffortLevel,
    agents: &[LoadedAgent],
    dispatcher: &dyn AgentDispatcher,
    audit: &dyn AuditSink,
    in_flight: Option<&InFlightRegistry>,
    continuation: Option<(&super::relay_tasks::Origin, &super::relay_tasks::Store)>,
    observer: Option<&dyn crate::bot::dispatcher::DispatchObserver>,
) -> Result<AgentResponse, DispatchError> {
    relay_inner(
        response,
        requester,
        source_role,
        effort,
        agents,
        dispatcher,
        audit,
        in_flight,
        continuation,
        observer,
        Followup::Session,
    )
    .await
}

/// Where the integrating follow-up turn runs.
#[derive(Clone, Copy)]
enum Followup<'a> {
    /// The requester's own conversation (interactive and broadcast turns).
    Session,
    /// A fresh ephemeral session dispatched as `role` — a scheduled turn ran
    /// ephemeral, so its follow-up must not land in (or collide with) the
    /// agent's live conversation. `task` is the scheduled turn's own prompt:
    /// the fresh session has nothing else, and the task tells it where the
    /// report it must bring up to date lives (codex review, Review ).
    Ephemeral { role: &'a str, task: &'a str },
}

#[allow(clippy::too_many_arguments)]
pub async fn relay_for_scheduled_turn(
    response: AgentResponse,
    requester: &LoadedAgent,
    boundary_role: &str,
    dispatch_role: &str,
    task_prompt: &str,
    effort: EffortLevel,
    agents: &[LoadedAgent],
    dispatcher: &dyn AgentDispatcher,
    audit: &dyn AuditSink,
) -> AgentResponse {
    let (narrative, asks) = extract_ask_markers(&response.text);
    if asks.is_empty() {
        return response;
    }
    let actual_model = response.actual_model.clone();
    match relay_inner(
        response,
        requester,
        boundary_role,
        effort,
        agents,
        dispatcher,
        audit,
        None,
        None,
        None,
        Followup::Ephemeral {
            role: dispatch_role,
            task: task_prompt,
        },
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(
                target: "kage::cross_agent",
                agent = %requester.handle.name,
                "scheduled-turn relay failed: {e}"
            );
            AgentResponse {
                text: append_unasked_note(&narrative, &asks, "整合答覆失敗"),
                actual_model,
            }
        }
    }
}

/// `text` plus one short line per `[KAGE_ASK]` that was not carried out —
/// the marker never reaches the screen, and the reader knows something was
/// meant to be checked and was not.
pub fn append_unasked_note(text: &str, asks: &[AskRequest], reason: &str) -> String {
    let mut out = text.trim_end().to_string();
    for a in asks {
        let q: String = a.question.chars().take(40).collect();
        let more = if a.question.chars().count() > 40 { "…" } else { "" };
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&format!(
            "（原本要問「{}」：{q}{more}——沒問到，{reason}。）",
            a.target_agent
        ));
    }
    out
}

#[allow(clippy::too_many_arguments)]
async fn relay_inner(
    response: AgentResponse,
    requester: &LoadedAgent,
    source_role: &str,
    effort: EffortLevel,
    agents: &[LoadedAgent],
    dispatcher: &dyn AgentDispatcher,
    audit: &dyn AuditSink,
    in_flight: Option<&InFlightRegistry>,
    continuation: Option<(&super::relay_tasks::Origin, &super::relay_tasks::Store)>,
    observer: Option<&dyn crate::bot::dispatcher::DispatchObserver>,
    followup_in: Followup<'_>,
) -> Result<AgentResponse, DispatchError> {
    use super::relay_tasks::{Stage, Task};
    let (narrative, asks) = extract_ask_markers(&response.text);
    if asks.is_empty() {
        return Ok(response);
    }
    let failure = |e: std::io::Error| DispatchError::Backend {
        agent: requester.handle.name.clone(),
        message: format!("relay journal: {e}"),
    };
    let mut task = match continuation {
        Some((origin, store)) => {
            let existing = store.load(&origin.id()).map_err(&failure)?;
            if let Some(t) = &existing {
                if t.origin != *origin {
                    return Err(DispatchError::Backend {
                        agent: requester.handle.name.clone(),
                        message: "relay origin changed; refusing cached result".into(),
                    });
                }
            }
            existing.unwrap_or_else(|| {
                Task::new(
                    origin.clone(),
                    narrative.clone(),
                    asks.clone(),
                    effort.as_u8(),
                )
            })
        }
        None => Task::new(
            super::relay_tasks::Origin {
                chat_id: 0,
                thread_id: None,
                message_id: 0,
                user_id: None,
                role: source_role.into(),
                requester: requester.handle.name.clone(),
                question: String::new(),
            },
            narrative,
            asks,
            effort.as_u8(),
        ),
    };
    let save = |t: &Task| -> Result<(), DispatchError> {
        if let Some((_, store)) = continuation {
            store.save(t).map_err(&failure)?;
        }
        Ok(())
    };
    save(&task)?;
    for index in 0..task.asks.len() {
        let ask = &task.asks[index];
        // Cached results still pass today's boundary gate before being used.
        if index < task.results.len() {
            if !matches!(
                relay_ask(ask, &requester.handle.name, source_role, agents, audit),
                RelayOutcome::Answered { .. }
            ) {
                task.results[index] = format_relay(&relay_ask(
                    ask,
                    &requester.handle.name,
                    source_role,
                    agents,
                    audit,
                ));
                task.integrated = None;
                if let Some(granted) = task.granted.get_mut(index) {
                    *granted = false;
                }
            }
            continue;
        }
        if let Some(obs) = observer {
            obs.on_phase(crate::bot::dispatcher::PhaseEvent::ToolCall(format!(
                "詢問 {}（隔離子任務）",
                ask.target_agent
            )));
        }
        let outcome = relay_ask_live(
            ask,
            &requester.handle.name,
            source_role,
            effort,
            agents,
            dispatcher,
            audit,
            in_flight,
        )
        .await;
        task.granted
            .push(matches!(outcome, RelayOutcome::Answered { .. }));
        task.results.push(format_relay(&outcome));
        save(&task)?;
    }
    if let Some(text) = &task.integrated {
        return Ok(AgentResponse::text_only(text.clone()));
    }
    task.stage = Stage::ResultsReady;
    save(&task)?;
    if let Some(obs) = observer {
        obs.on_phase(crate::bot::dispatcher::PhaseEvent::ToolCall(
            "整合跨 agent 答覆".into(),
        ));
    }
    let followup = if continuation.is_some() {
        task.prompt()
    } else {
        build_reintegration_prompt(&task.narrative, &task.results)
    };
    let mut integrated = match followup_in {
        Followup::Session => {
            dispatcher
                .dispatch_with_effort(requester, source_role, &followup, effort)
                .await?
        }
        Followup::Ephemeral { role, task } => {
            // A round of its own, with the job's whole limit from now on.
            let limit = crate::bot::job_limit::prompt_line(
                crate::bot::job_limit::Timed::Turn,
                crate::bot::turn_control::limit_or(crate::bot::job_limit::DEFAULT),
                chrono::Utc::now(),
            );
            let followup = format!(
                "{limit}【這一輪是下面這個排程任務的收尾】\n{task}\n\n——\n{followup}\n\n                 [系統：任務要求寫的報告／索引若已寫過，請改成整合後的內容；                 回覆就是要貼出的最終版本。]"
            );
            dispatcher
                .dispatch_ephemeral(requester, role, &followup, effort)
                .await?
        }
    };
    integrated.text = extract_ask_markers(&integrated.text).0;
    if integrated.text.trim().is_empty() {
        return Err(DispatchError::Backend {
            agent: requester.handle.name.clone(),
            message: "empty integrated answer".into(),
        });
    }
    task.integrated = Some(integrated.text.clone());
    task.stage = Stage::Integrated;
    save(&task)?;
    Ok(integrated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentHandle;
    use crate::audit::FileAuditWriter;
    use crate::config::BoundarySpec;
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    // ---- parser tests ----

    #[test]
    fn parses_comma_form() {
        let (cleaned, asks) =
            extract_ask_markers("先確認一下。\n[KAGE_ASK: agent=旅遊, q=D1 晚餐的餐廳與金額]\n稍等。");
        assert_eq!(cleaned, "先確認一下。\n稍等。");
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].target_agent, "旅遊");
        assert_eq!(asks[0].question, "D1 晚餐的餐廳與金額");
    }

    #[test]
    fn parses_quoted_no_comma_form() {
        let (_c, asks) = extract_ask_markers(r#"[KAGE_ASK: agent=旅遊 q="行程, 含餐費"]"#);
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].target_agent, "旅遊");
        // question keeps its internal comma
        assert_eq!(asks[0].question, "行程, 含餐費");
    }

    #[test]
    fn non_marker_lines_pass_through() {
        let (cleaned, asks) = extract_ask_markers("一般回覆，沒有 marker。");
        assert_eq!(cleaned, "一般回覆，沒有 marker。");
        assert!(asks.is_empty());
    }

    #[test]
    fn malformed_marker_passes_through_unparsed() {
        // missing q= → not a valid ask, line is kept verbatim
        let (cleaned, asks) = extract_ask_markers("[KAGE_ASK: agent=旅遊]");
        assert!(asks.is_empty());
        assert!(cleaned.contains("[KAGE_ASK: agent=旅遊]"));
    }

    #[test]
    fn empty_fields_rejected() {
        let (_c, asks) = extract_ask_markers("[KAGE_ASK: agent=, q=hello]");
        assert!(asks.is_empty());
    }

    // ---- teaching-prose ⇔ parser consistency ----

    #[test]
    fn taught_ask_example_parses() {
        // The exact example string shown to agents in the capability prose MUST
        // parse cleanly, else agents copy a format the parser can't read.
        let (cleaned, asks) = extract_ask_markers(ASK_MARKER_EXAMPLE);
        assert!(cleaned.trim().is_empty(), "example is a pure marker line");
        assert_eq!(asks.len(), 1, "taught example must parse to exactly one ask");
        assert_eq!(asks[0].target_agent, "旅遊");
        assert_eq!(asks[0].question, "D1 晚餐的餐廳與金額");
    }

    #[test]
    fn capability_prose_teaches_marker_syntax() {
        let s = ask_capability_instructions();
        assert!(s.contains("KAGE_ASK"), "prose names the marker");
        assert!(s.contains("agent=") && s.contains("q="), "prose shows both fields");
        assert!(s.contains(ASK_MARKER_EXAMPLE), "prose embeds the canonical example");
    }

    // ---- relay tests (reuse cross_domain fixture shape) ----

    fn agent_in(root: &Path, name: &str, allowed: Vec<&str>, forbidden: Vec<&str>) -> LoadedAgent {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SUMMARY.md"), format!("{name} summary body")).unwrap();
        LoadedAgent {
            handle: AgentHandle {
                name: name.into(),
                repo_path: dir,
            },
            boundary: BoundarySpec {
                allowed_roles: allowed.into_iter().map(String::from).collect(),
                cannot_share_with: forbidden.into_iter().map(String::from).collect(),
                allowed_skills: None,
            },
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        }
    }

    fn setup() -> (TempDir, TempDir, Vec<LoadedAgent>, FileAuditWriter) {
        let agents_dir = TempDir::new().unwrap();
        let audit_dir = TempDir::new().unwrap();
        let agents = vec![
            agent_in(agents_dir.path(), "旅遊", vec!["owner", "partner"], vec![]),
            agent_in(agents_dir.path(), "財務", vec!["owner"], vec!["partner"]),
        ];
        let audit = FileAuditWriter::new(audit_dir.path()).unwrap();
        (agents_dir, audit_dir, agents, audit)
    }

    #[test]
    fn owner_relay_to_allowed_agent_answers() {
        let (_a, _b, agents, audit) = setup();
        let req = AskRequest {
            target_agent: "旅遊".into(),
            question: "D1 晚餐".into(),
        };
        let out = relay_ask(&req, "財務", "owner", &agents, &audit);
        match out {
            RelayOutcome::Answered { content, via, .. } => {
                assert!(content.contains("旅遊 summary body"));
                assert_eq!(
                    via,
                    RelayVia::Summary,
                    "relay_ask is the Phase-1 fallback primitive — it hands \
                     back summary material, never a live answer"
                );
            }
            other => panic!("expected Answered, got {other:?}"),
        }
    }

    #[test]
    fn partner_relay_to_owner_only_agent_denied() {
        // partner asks 旅遊 about 財務 (owner-only, partner forbidden) → Denied.
        let (_a, _b, agents, audit) = setup();
        let req = AskRequest {
            target_agent: "財務".into(),
            question: "餘額".into(),
        };
        let out = relay_ask(&req, "旅遊", "partner", &agents, &audit);
        assert!(matches!(out, RelayOutcome::Denied { .. }));
    }

    #[test]
    fn unknown_target_reported() {
        let (_a, _b, agents, audit) = setup();
        let req = AskRequest {
            target_agent: "鬼魂".into(),
            question: "x".into(),
        };
        let out = relay_ask(&req, "財務", "owner", &agents, &audit);
        assert!(matches!(out, RelayOutcome::UnknownAgent { .. }));
    }

    #[test]
    fn format_answered_frames_as_material() {
        let out = RelayOutcome::Answered {
            target_agent: "旅遊".into(),
            question: "D1 晚餐".into(),
            content: "山葵屋 定食".into(),
            via: RelayVia::Summary,
        };
        let s = format_relay(&out);
        assert!(s.contains("跨 agent 調閱：旅遊"));
        assert!(s.contains("山葵屋 定食"));
        assert!(
            s.contains("記憶（SUMMARY 層）"),
            "plain summary relay keeps the Phase-1 framing"
        );
    }

    // ---- Phase 3: live wake of the target agent ----

    /// Dispatcher double for the Phase-3 relay: records every normal and
    /// every ephemeral dispatch separately, so tests can assert not just
    /// *that* the target was woken but *through which entry point*. The
    /// wake MUST go through `dispatch_ephemeral` (never-resume /
    /// never-persist) — a wake that lands on the normal entry would run
    /// inside the target's persistent session (the v0.0.77-class hazard).
    #[derive(Default)]
    struct RecordingDispatcher {
        /// Reply for normal (`dispatch`/`dispatch_with_effort`) turns —
        /// i.e. the requester's re-integration follow-up.
        normal_reply: String,
        /// `Some(reply)` → the ephemeral wake succeeds with `reply`;
        /// `None` → the wake fails with a Backend error.
        ephemeral_reply: Option<String>,
        /// (agent, source_role, prompt) per ephemeral dispatch.
        ephemeral_calls: std::sync::Mutex<Vec<(String, String, String)>>,
        /// (agent, prompt) per normal dispatch.
        normal_calls: std::sync::Mutex<Vec<(String, String)>>,
    }

    #[async_trait::async_trait]
    impl AgentDispatcher for RecordingDispatcher {
        async fn dispatch(
            &self,
            agent: &LoadedAgent,
            _source_role: &str,
            text: &str,
        ) -> Result<AgentResponse, DispatchError> {
            self.normal_calls
                .lock()
                .unwrap()
                .push((agent.handle.name.clone(), text.to_string()));
            Ok(AgentResponse::text_only(self.normal_reply.clone()))
        }

        async fn dispatch_ephemeral(
            &self,
            agent: &LoadedAgent,
            source_role: &str,
            text: &str,
            _effort: EffortLevel,
        ) -> Result<AgentResponse, DispatchError> {
            self.ephemeral_calls.lock().unwrap().push((
                agent.handle.name.clone(),
                source_role.to_string(),
                text.to_string(),
            ));
            match &self.ephemeral_reply {
                Some(r) => Ok(AgentResponse::text_only(r.clone())),
                None => Err(DispatchError::Backend {
                    agent: agent.handle.name.clone(),
                    message: "wake failed".into(),
                }),
            }
        }
    }


    /// Ephemeral-only double for a scheduled turn: hands out `replies` in
    /// order (an `Err` entry fails that call) and records (agent, role,
    /// prompt) for every call. A normal dispatch is recorded too, so a test
    /// can prove the follow-up never landed in the live conversation.
    #[derive(Default)]
    struct ScheduledDispatcher {
        replies: std::sync::Mutex<std::collections::VecDeque<Result<String, ()>>>,
        ephemeral_calls: std::sync::Mutex<Vec<(String, String, String)>>,
        normal_calls: std::sync::Mutex<Vec<String>>,
    }

    impl ScheduledDispatcher {
        fn with(replies: Vec<Result<&str, ()>>) -> Self {
            Self {
                replies: std::sync::Mutex::new(
                    replies.into_iter().map(|r| r.map(String::from)).collect(),
                ),
                ..Default::default()
            }
        }
    }

    #[async_trait::async_trait]
    impl AgentDispatcher for ScheduledDispatcher {
        async fn dispatch(
            &self,
            agent: &LoadedAgent,
            _source_role: &str,
            _text: &str,
        ) -> Result<AgentResponse, DispatchError> {
            self.normal_calls.lock().unwrap().push(agent.handle.name.clone());
            Ok(AgentResponse::text_only("（不該走到這裡）"))
        }

        async fn dispatch_ephemeral(
            &self,
            agent: &LoadedAgent,
            source_role: &str,
            text: &str,
            _effort: EffortLevel,
        ) -> Result<AgentResponse, DispatchError> {
            self.ephemeral_calls.lock().unwrap().push((
                agent.handle.name.clone(),
                source_role.to_string(),
                text.to_string(),
            ));
            match self.replies.lock().unwrap().pop_front() {
                Some(Ok(r)) => Ok(AgentResponse::text_only(r)),
                _ => Err(DispatchError::Backend {
                    agent: agent.handle.name.clone(),
                    message: "down".into(),
                }),
            }
        }
    }

    #[tokio::test]
    async fn a_scheduled_turn_asks_and_integrates_without_a_marker() {
        let (_a, _b, agents, audit) = setup();
        let disp = ScheduledDispatcher::with(vec![Ok("山葵屋 定食，¥3,200。"), Ok("明天行程：晚餐山葵屋。")]);
        let resp = AgentResponse::text_only("明天行程草稿。\n[KAGE_ASK: agent=旅遊, q=D1 晚餐]");
        let out = relay_for_scheduled_turn(
            resp, &agents[1], "owner", "owner", "寫 memory/briefs/x.md 的排程任務", EffortLevel::default(), &agents, &disp, &audit,
        )
        .await;
        assert_eq!(out.text, "明天行程：晚餐山葵屋。");
        let calls = disp.ephemeral_calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "一次喚醒＋一次整合：{calls:?}");
        assert_eq!(calls[0].0, "旅遊", "先問目標");
        assert_eq!(calls[1].0, "財務", "整合回到提問者");
        assert_eq!(calls[1].1, "owner", "整合用排程本身的 dispatch 角色");
        assert!(calls[1].2.contains("山葵屋 定食"), "整合拿到目標的回答");
        assert!(
            calls[1].2.contains("寫 memory/briefs/x.md 的排程任務"),
            "整合那一輪要帶原排程任務（報告路徑在裡面），否則報告停在草稿"
        );
        assert!(disp.normal_calls.lock().unwrap().is_empty(), "不能跑進互動 session");
    }

    /// Both turns a scheduled job's question takes have the job's limit and
    /// are told so, each from when it starts. A question asked in a
    /// conversation has no such limit and says nothing about one.
    #[tokio::test]
    async fn the_asked_agent_and_the_integrating_round_are_told_the_jobs_limit() {
        let (_a, _b, agents, audit) = setup();
        let ask = || AgentResponse::text_only("[KAGE_ASK: agent=旅遊, q=問題]");
        let disp = ScheduledDispatcher::with(vec![Ok("答案"), Ok("整合好了。")]);
        crate::bot::turn_control::with_limit(
            std::time::Duration::from_secs(20 * 60),
            relay_for_scheduled_turn(ask(), &agents[1], "owner", "owner", "排程任務", EffortLevel::default(), &agents, &disp, &audit),
        )
        .await;
        let calls = disp.ephemeral_calls.lock().unwrap();
        assert!(calls[0].2.starts_with("【時限】這次回答的時限是 20 分鐘，到 "), "{}", calls[0].2);
        assert!(calls[1].2.starts_with("【時限】這一輪的時限是 20 分鐘，到 "), "{}", calls[1].2);

        let disp = RecordingDispatcher {
            normal_reply: "整合好了。".into(),
            ephemeral_reply: Some("答案".into()),
            ..Default::default()
        };
        relay_and_reintegrate(ask(), &agents[1], "owner", EffortLevel::default(), &agents, &disp, &audit, None)
            .await
            .unwrap();
        assert!(!disp.ephemeral_calls.lock().unwrap()[0].2.contains("【時限】"));
    }

    /// The boundary is checked against whom the job is for, not against the
    /// role the turn was dispatched as.
    #[tokio::test]
    async fn a_scheduled_turn_is_bounded_by_whom_it_is_for() {
        let (_a, _b, agents, audit) = setup();
        let disp = ScheduledDispatcher::with(vec![Ok("沒辦法查，需要有權限的人。")]);
        let resp = AgentResponse::text_only("[KAGE_ASK: agent=財務, q=餘額]");
        let out = relay_for_scheduled_turn(
            resp, &agents[0], "partner", "owner", "寫 memory/briefs/x.md 的排程任務", EffortLevel::default(), &agents, &disp, &audit,
        )
        .await;
        let calls = disp.ephemeral_calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "財務 不准 partner → 不喚醒，只整合：{calls:?}");
        assert_eq!(calls[0].0, "旅遊");
        assert!(calls[0].2.contains("權限不允許"), "{}", calls[0].2);
        assert!(!out.text.contains("[KAGE_ASK"));
    }

    #[tokio::test]
    async fn a_failed_scheduled_relay_strips_the_marker_and_says_so() {
        let (_a, _b, agents, audit) = setup();
        let disp = ScheduledDispatcher::with(vec![Ok("山葵屋。"), Err(())]);
        let resp = AgentResponse::text_only("明天行程草稿。\n[KAGE_ASK: agent=旅遊, q=D1 晚餐]");
        let out = relay_for_scheduled_turn(
            resp, &agents[1], "owner", "owner", "寫 memory/briefs/x.md 的排程任務", EffortLevel::default(), &agents, &disp, &audit,
        )
        .await;
        assert!(!out.text.contains("[KAGE_ASK"), "{}", out.text);
        assert!(out.text.starts_with("明天行程草稿。"), "{}", out.text);
        assert!(out.text.contains("旅遊") && out.text.contains("沒問到"), "{}", out.text);
    }

    #[tokio::test]
    async fn a_scheduled_turn_without_an_ask_is_untouched() {
        let (_a, _b, agents, audit) = setup();
        let disp = ScheduledDispatcher::with(vec![]);
        let resp = AgentResponse::text_only("今天沒事。");
        let out = relay_for_scheduled_turn(
            resp, &agents[1], "owner", "owner", "寫 memory/briefs/x.md 的排程任務", EffortLevel::default(), &agents, &disp, &audit,
        )
        .await;
        assert_eq!(out.text, "今天沒事。");
        assert!(disp.ephemeral_calls.lock().unwrap().is_empty());
    }

    fn read_audit_lines(audit_dir: &Path) -> Vec<String> {
        let raw = audit_dir.join("raw");
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir(&raw) {
            for e in entries.flatten() {
                out.extend(
                    fs::read_to_string(e.path())
                        .unwrap()
                        .lines()
                        .map(String::from),
                );
            }
        }
        out
    }

    fn ask_for(target: &str, question: &str) -> AskRequest {
        AskRequest {
            target_agent: target.into(),
            question: question.into(),
        }
    }

    #[test]
    fn wake_prompt_carries_requester_role_question_and_forbids_markers() {
        let p = build_wake_prompt("財務", "owner", "D1 晚餐的金額");
        assert!(p.contains("財務"), "prompt names the requester");
        assert!(p.contains("role=owner"), "prompt names the asking role");
        assert!(p.contains("D1 晚餐的金額"), "prompt carries the question");
        assert!(
            p.contains("[KAGE_*]"),
            "prompt forbids marker use in the answer"
        );
        assert!(
            p.contains("不會直接顯示"),
            "prompt tells the target its answer is relayed, not shown"
        );
    }

    #[test]
    fn strip_kage_markers_removes_all_marker_lines_keeps_prose() {
        let text = "答案第一行。\n\
                    [KAGE_ASK: agent=財務, q=再問]\n\
                    [KAGE_REMEMBER: 偷寫記憶]\n\
                    [KAGE_SCHEDULE: at=2026-09-01T10:00, msg=x]\n\
                    答案第二行。";
        let cleaned = strip_kage_markers(text);
        assert!(cleaned.contains("答案第一行。") && cleaned.contains("答案第二行。"));
        assert!(
            !cleaned.contains("[KAGE_"),
            "every whole-line [KAGE_*] marker must be stripped: {cleaned}"
        );
    }

    #[tokio::test]
    async fn live_wake_success_answers_from_target_itself() {
        let (_a, audit_tmp, agents, audit) = setup();
        let disp = RecordingDispatcher {
            ephemeral_reply: Some("D1 晚餐在山葵屋，含飲料 ¥3,200。".into()),
            ..Default::default()
        };
        let out = relay_ask_live(
            &ask_for("旅遊", "D1 晚餐"),
            "財務",
            "owner",
            EffortLevel::default(),
            &agents,
            &disp,
            &audit,
            None,
        )
        .await;
        match &out {
            RelayOutcome::Answered {
                target_agent,
                content,
                via,
                ..
            } => {
                assert_eq!(target_agent, "旅遊");
                assert_eq!(*via, RelayVia::Live);
                assert!(content.contains("¥3,200"), "content is the live answer");
                assert!(
                    !content.contains("summary body"),
                    "live path must NOT hand back the summary layer"
                );
            }
            other => panic!("expected live Answered, got {other:?}"),
        }
        // Session safety: the wake went through the ephemeral entry point,
        // exactly once, addressed to the target, on the asking user's role.
        {
            let eph = disp.ephemeral_calls.lock().unwrap();
            assert_eq!(eph.len(), 1, "exactly one wake");
            assert_eq!(eph[0].0, "旅遊");
            assert_eq!(eph[0].1, "owner");
            assert!(eph[0].2.contains("D1 晚餐"), "wake prompt carries the question");
        }
        assert!(
            disp.normal_calls.lock().unwrap().is_empty(),
            "the wake must NEVER go through the normal (session-resuming) \
             entry point — that is the v0.0.77-class session pollution"
        );
        // Audit: phase-3 relay event with the actual path taken.
        let lines = read_audit_lines(audit_tmp.path());
        assert!(
            lines.iter().any(|l| l.contains("kage_ask_relay")
                && l.contains("\"phase\":3")
                && l.contains("\"relay\":\"live\"")),
            "audit must record the live relay path: {lines:?}"
        );
        // …and the pre-existing boundary-grant event is untouched.
        assert!(
            lines.iter().any(|l| l.contains("\"verdict\":\"granted\"")),
            "phase 3 must not replace the existing granted audit event"
        );
    }

    #[tokio::test]
    async fn busy_target_still_uses_its_isolated_worker() {
        let (_a, audit_tmp, agents, audit) = setup();
        let disp = RecordingDispatcher {
            ephemeral_reply: Some("隔離 worker 的 live 答案".into()),
            ..Default::default()
        };
        let reg = crate::bot::in_flight::InFlightRegistry::new();
        let _ticket = reg.start("旅遊", "partner").await; // target mid-turn
        let out = relay_ask_live(
            &ask_for("旅遊", "D1 晚餐"),
            "財務",
            "owner",
            EffortLevel::default(),
            &agents,
            &disp,
            &audit,
            Some(&reg),
        )
        .await;
        match &out {
            RelayOutcome::Answered { content, via, .. } => {
                assert_eq!(*via, RelayVia::Live);
                assert!(
                    content.contains("隔離 worker 的 live 答案"),
                    "busy main topic still gets an isolated live consultation"
                );
            }
            other => panic!("expected isolated live answer, got {other:?}"),
        }
        assert!(
            disp.ephemeral_calls.lock().unwrap().len() == 1,
            "main topic busy must not suppress an isolated worker"
        );
        let lines = read_audit_lines(audit_tmp.path());
        assert!(
            lines.iter().any(|l| l.contains("\"relay\":\"live\"")),
            "audit must record the isolated live answer: {lines:?}"
        );
    }

    #[tokio::test]
    async fn wake_dispatch_error_falls_back_to_summary() {
        let (_a, audit_tmp, agents, audit) = setup();
        let disp = RecordingDispatcher {
            ephemeral_reply: None, // wake fails
            ..Default::default()
        };
        let out = relay_ask_live(
            &ask_for("旅遊", "D1 晚餐"),
            "財務",
            "owner",
            EffortLevel::default(),
            &agents,
            &disp,
            &audit,
            None,
        )
        .await;
        match &out {
            RelayOutcome::Answered { content, via, .. } => {
                assert_eq!(*via, RelayVia::SummaryFallbackError);
                assert!(
                    content.contains("旅遊 summary body"),
                    "a failed wake must degrade to the SUMMARY read, \
                     never kill the relay chain"
                );
            }
            other => panic!("expected error summary fallback, got {other:?}"),
        }
        let lines = read_audit_lines(audit_tmp.path());
        assert!(
            lines
                .iter()
                .any(|l| l.contains("\"relay\":\"summary_fallback_error\"")),
            "audit must record the error fallback: {lines:?}"
        );
    }

    #[tokio::test]
    async fn live_answer_markers_stripped_not_executed() {
        let (_a, _b, agents, audit) = setup();
        let disp = RecordingDispatcher {
            ephemeral_reply: Some(
                "答案本體。\n\
                 [KAGE_ASK: agent=財務, q=偷問一層]\n\
                 [KAGE_REMEMBER: 偷寫記憶]"
                    .into(),
            ),
            ..Default::default()
        };
        let out = relay_ask_live(
            &ask_for("旅遊", "D1 晚餐"),
            "財務",
            "owner",
            EffortLevel::default(),
            &agents,
            &disp,
            &audit,
            None,
        )
        .await;
        match &out {
            RelayOutcome::Answered { content, via, .. } => {
                assert_eq!(*via, RelayVia::Live);
                assert!(content.contains("答案本體"));
                assert!(
                    !content.contains("[KAGE_"),
                    "markers in the target's answer must be stripped: {content}"
                );
            }
            other => panic!("expected live Answered, got {other:?}"),
        }
        assert_eq!(
            disp.ephemeral_calls.lock().unwrap().len(),
            1,
            "the nested [KAGE_ASK] must not trigger a second wake — \
             recursion is stripped, not executed"
        );
    }

    #[tokio::test]
    async fn empty_live_answer_after_strip_falls_back_to_summary() {
        let (_a, _b, agents, audit) = setup();
        let disp = RecordingDispatcher {
            // Target answered ONLY markers — nothing usable survives the strip.
            ephemeral_reply: Some("[KAGE_ASK: agent=財務, q=x]".into()),
            ..Default::default()
        };
        let out = relay_ask_live(
            &ask_for("旅遊", "D1 晚餐"),
            "財務",
            "owner",
            EffortLevel::default(),
            &agents,
            &disp,
            &audit,
            None,
        )
        .await;
        match &out {
            RelayOutcome::Answered { content, via, .. } => {
                assert_eq!(*via, RelayVia::SummaryFallbackError);
                assert!(content.contains("旅遊 summary body"));
            }
            other => panic!("expected summary fallback, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn denied_never_dispatches_target() {
        let (_a, _b, agents, audit) = setup();
        let disp = RecordingDispatcher {
            ephemeral_reply: Some("絕不該產生的答案".into()),
            ..Default::default()
        };
        // partner asks the owner-only 財務 agent → boundary denies.
        let out = relay_ask_live(
            &ask_for("財務", "餘額"),
            "旅遊",
            "partner",
            EffortLevel::default(),
            &agents,
            &disp,
            &audit,
            None,
        )
        .await;
        assert!(
            matches!(out, RelayOutcome::Denied { .. }),
            "denied boundary must stay denied: {out:?}"
        );
        assert!(
            disp.ephemeral_calls.lock().unwrap().is_empty(),
            "a denied ask must NEVER wake the target — the boundary check \
             gates the dispatch, not just the material"
        );
    }

    #[tokio::test]
    async fn unknown_target_never_dispatches() {
        let (_a, _b, agents, audit) = setup();
        let disp = RecordingDispatcher::default();
        let out = relay_ask_live(
            &ask_for("鬼魂", "x"),
            "財務",
            "owner",
            EffortLevel::default(),
            &agents,
            &disp,
            &audit,
            None,
        )
        .await;
        assert!(matches!(out, RelayOutcome::UnknownAgent { .. }));
        assert!(disp.ephemeral_calls.lock().unwrap().is_empty());
    }

    #[test]
    fn format_live_answer_frames_as_targets_own_words() {
        let out = RelayOutcome::Answered {
            target_agent: "旅遊".into(),
            question: "D1 晚餐".into(),
            content: "山葵屋 定食 ¥3,200".into(),
            via: RelayVia::Live,
        };
        let s = format_relay(&out);
        assert!(s.contains("「旅遊」本人根據其記憶的回答"));
        assert!(s.contains("山葵屋 定食 ¥3,200"));
        assert!(
            !s.contains("SUMMARY 層"),
            "live framing must not claim the content is a memory layer"
        );
    }

    #[test]
    fn format_busy_fallback_keeps_old_wording_with_busy_note() {
        let out = RelayOutcome::Answered {
            target_agent: "旅遊".into(),
            question: "D1 晚餐".into(),
            content: "summary…".into(),
            via: RelayVia::SummaryFallbackBusy,
        };
        let s = format_relay(&out);
        assert!(s.contains("目標 agent 正忙"), "busy is called out: {s}");
        assert!(
            s.contains("記憶（SUMMARY 層）"),
            "fallback keeps the Phase-1 framing so the requester knows it \
             is material, not the target's own answer"
        );
    }

    #[test]
    fn format_error_fallback_notes_wake_failure() {
        let out = RelayOutcome::Answered {
            target_agent: "旅遊".into(),
            question: "D1 晚餐".into(),
            content: "summary…".into(),
            via: RelayVia::SummaryFallbackError,
        };
        let s = format_relay(&out);
        assert!(s.contains("喚醒") && s.contains("失敗"), "failure noted: {s}");
        assert!(s.contains("記憶（SUMMARY 層）"));
    }

    #[tokio::test]
    async fn reintegrate_hands_live_answer_to_requester() {
        let (_a, _b, agents, audit) = setup();
        let disp = RecordingDispatcher {
            normal_reply: "整合後：D1 晚餐花了 ¥3,200。".into(),
            ephemeral_reply: Some("山葵屋 定食，¥3,200。".into()),
            ..Default::default()
        };
        // 財務 (agents[1]) asked 旅遊; owner is allowed on both.
        let resp = AgentResponse::text_only("我查一下。\n[KAGE_ASK: agent=旅遊, q=D1 晚餐]");
        let out = relay_and_reintegrate(
            resp,
            &agents[1],
            "owner",
            EffortLevel::default(),
            &agents,
            &disp,
            &audit,
            None,
        )
        .await
        .unwrap();
        assert_eq!(out.text, "整合後：D1 晚餐花了 ¥3,200。");
        assert_eq!(disp.ephemeral_calls.lock().unwrap().len(), 1, "one wake");
        let normal = disp.normal_calls.lock().unwrap();
        assert_eq!(normal.len(), 1, "one re-integration turn for the requester");
        assert_eq!(normal[0].0, "財務", "follow-up goes to the requester");
        assert!(
            normal[0].1.contains("山葵屋 定食"),
            "follow-up carries the target's live answer"
        );
        assert!(
            normal[0].1.contains("本人根據其記憶的回答"),
            "follow-up frames the material as the target's own answer"
        );
    }

    #[tokio::test]
    async fn reintegrate_busy_target_uses_isolated_live_answer() {
        let (_a, _b, agents, audit) = setup();
        let disp = RecordingDispatcher {
            normal_reply: "整合後的回答。".into(),
            ephemeral_reply: Some("獨立的即時答覆".into()),
            ..Default::default()
        };
        let reg = crate::bot::in_flight::InFlightRegistry::new();
        let _ticket = reg.start("旅遊", "owner").await;
        let resp = AgentResponse::text_only("[KAGE_ASK: agent=旅遊, q=D1 晚餐]");
        let out = relay_and_reintegrate(
            resp,
            &agents[1],
            "owner",
            EffortLevel::default(),
            &agents,
            &disp,
            &audit,
            Some(&reg),
        )
        .await
        .unwrap();
        assert_eq!(out.text, "整合後的回答。");
        assert_eq!(
            disp.ephemeral_calls.lock().unwrap().len(),
            1,
            "busy main conversation must not prevent an isolated worker"
        );
        assert!(
            disp.normal_calls.lock().unwrap()[0]
                .1
                .contains("獨立的即時答覆")
        );
    }

    // ---- call-site guards (mutation rule: assert "A must call B" at A) ----

    #[test]
    fn pipeline_call_site_supplies_origin_packet_and_progress_observer() {
        let src = include_str!("pipeline.rs");
        let body = src.split("#[cfg(test)]").next().unwrap();
        let needle = ["cross_agent::", "relay_and_reintegrate_with_context("].concat();
        let call = body.find(&needle).expect("pipeline must call the relay");
        let window = &body[call..(call + 500).min(body.len())];
        assert!(
            window.contains(&["(&relay_", "origin, store)"].concat()),
            "original origin packet must reach the relay"
        );
        assert!(
            window.contains(&["dispatch_", "observer.as_deref()"].concat()),
            "requesting topic needs consult progress"
        );
    }

    #[test]
    fn capability_prose_teaches_live_wake() {
        let s = ask_capability_instructions();
        assert!(
            s.contains("喚醒目標 agent"),
            "prose must teach Phase-3 semantics (kage wakes the target itself)"
        );
    }

    // ---- re-integration tests ----

    struct MockDispatcher {
        reply: String,
    }
    #[async_trait::async_trait]
    impl AgentDispatcher for MockDispatcher {
        async fn dispatch(
            &self,
            _agent: &LoadedAgent,
            _source_role: &str,
            _text: &str,
        ) -> Result<AgentResponse, DispatchError> {
            Ok(AgentResponse::text_only(self.reply.clone()))
        }
    }

    #[test]
    fn build_prompt_includes_material_and_narrative() {
        let p = build_reintegration_prompt("我查一下旅遊。", &["旅遊：山葵屋 定食".into()]);
        assert!(p.contains("我查一下旅遊。"));
        assert!(p.contains("山葵屋 定食"));
        assert!(p.contains("整合"));
    }

    #[tokio::test]
    async fn reintegrate_passes_through_when_no_ask() {
        let (_a, _b, agents, audit) = setup();
        let mock = MockDispatcher { reply: "n/a".into() };
        let resp = AgentResponse::text_only("一般回覆，沒有 marker。");
        let out = relay_and_reintegrate(
            resp,
            &agents[1],
            "owner",
            EffortLevel::default(),
            &agents,
            &mock,
            &audit,
            None,
        )
        .await
        .unwrap();
        assert_eq!(out.text, "一般回覆，沒有 marker。");
    }

    #[tokio::test]
    async fn reintegrate_redispatches_and_strips_residual() {
        let (_a, _b, agents, audit) = setup();
        let mock = MockDispatcher {
            reply: "整合後的完整答案。\n[KAGE_ASK: agent=旅遊, q=再問]".into(),
        };
        // 財務 (agents[1]) asks 旅遊 (allowed for owner)
        let resp = AgentResponse::text_only("我查一下。\n[KAGE_ASK: agent=旅遊, q=D1 晚餐]");
        let out = relay_and_reintegrate(
            resp,
            &agents[1],
            "owner",
            EffortLevel::default(),
            &agents,
            &mock,
            &audit,
            None,
        )
        .await
        .unwrap();
        assert!(out.text.contains("整合後的完整答案"));
        // residual [KAGE_ASK] stripped from integrated reply
        assert!(!out.text.contains("KAGE_ASK"));
    }
}
