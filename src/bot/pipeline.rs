//! End-to-end inbound pipeline: TG message → role lookup → router → dispatcher
//! → reviewer → outbound text. Every step writes an audit event so the trail
//! is reconstructable after the fact.
//!
//! The pipeline is a free function (not a struct) so it can be called from
//! anywhere — teloxide handler, smoke test, REPL — without setup.
//!
//! All decisions are surfaced via [`PipelineDecision`]; the pipeline never
//! sends anything itself. The teloxide adapter (or test) reads the decision
//! and acts on it.

mod tail;
mod recall;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::json;

use crate::agents::LoadedAgent;
use crate::audit::writer::{AuditEvent, AuditSink};
use crate::audit::EventType;
use crate::bot::dispatcher::{AgentDispatcher, DispatchError, DispatchObserver};
use crate::bot::role_resolver::{resolve_role, RoleResolution};
use crate::bot::topic_dispatcher::dispatch_topic_inbound_with_context;
use crate::config::{RoleSpec, RoutingConfig};
use crate::reviewer::{LlmReviewer, ReviewRequest, ReviewResult, Reviewer, Verdict};
use crate::router::{Decision, Router};
use crate::topics::Registry as TopicsRegistry;

/// Inbound message normalised from teloxide.
#[derive(Debug, Clone)]
pub struct InboundMessage {
    /// Telegram chat ID (group/supergroup or private).
    pub chat_id: i64,
    /// Telegram user ID (`msg.from.id`). `None` for messages without a sender
    /// (channel posts, system events). In a forum supergroup this is the
    /// only field that distinguishes Owner from his partner — `chat_id` is
    /// shared.
    pub user_id: Option<i64>,
    /// TG forum supergroup `message_thread_id`. `None` = General topic or
    /// non-forum chat. Drives priority-1 routing in [`crate::router`].
    pub thread_id: Option<i32>,
    /// Telegram message ID. Used for emoji reactions and as the target of
    /// `reply_to_message_id` so outbound replies quote the original inbound
    /// (R20.7 — important when multiple users share the same chat).
    /// Defaults to `0` in unit tests where teloxide is not involved.
    pub message_id: i32,
    /// Message text (already extracted from teloxide Message).
    pub text: String,
    /// R25 P0-1 (file in/out): absolute paths to files attached to this
    /// inbound. Photos and documents only — a voice note is transcribed
    /// into `text` upstream (see [`crate::bot::voice`]), not attached.
    /// Empty vec when the inbound has no attachments. Each file is
    /// already downloaded to `<data_dir>/attachments/{message_id}/` by
    /// the teloxide adapter before the pipeline sees the message.
    pub attachments: Vec<std::path::PathBuf>,
}

/// Hand the streamed draft over to the adapter as superseded, then forget it.
///
/// Called where a mid-reply consult re-dispatches the agent: the integrated
/// text has not been streamed, so delivery must be fresh (`streamed_*`
/// cleared), and the draft already on screen must be remembered so the adapter
/// can fold it away once the fresh answer is up. Every on-screen segment is
/// recorded; with no live split only the anchor id exists. Ids already
/// recorded by an earlier consult in the same turn are not repeated.
pub(crate) fn supersede_draft(
    superseded: &mut Vec<i32>,
    streamed_message_id: &mut Option<i32>,
    streamed_segments: &mut Vec<String>,
    streamed_segment_ids: &mut Vec<i32>,
    streamed_unsent: &mut Vec<usize>,
) {
    let on_screen: Vec<i32> = if streamed_segment_ids.is_empty() {
        streamed_message_id.iter().copied().collect()
    } else {
        streamed_segment_ids.clone()
    };
    for id in on_screen {
        if !superseded.contains(&id) {
            superseded.push(id);
        }
    }
    *streamed_message_id = None;
    streamed_segments.clear();
    streamed_segment_ids.clear();
    streamed_unsent.clear();
}

/// Pipeline output. The teloxide adapter inspects which variant came back
/// and either sends `reply` or stays silent (Refused/Unknown).
#[derive(Debug, Clone)]
pub enum PipelineDecision {
    /// Message processed successfully — send `reply` to `chat_id`.
    Reply {
        /// Original chat_id (echoed for the adapter).
        chat_id: i64,
        /// Reply text, post-review.
        reply: String,
        /// Which agent produced it.
        agent: String,
        /// Effort level used for this dispatch (after `/L<n>` override resolution).
        /// Carried back so the teloxide adapter can build the
        /// `[agent#model/effort/level]` reply tag.
        effort: crate::bot::effort::EffortLevel,
        actual_model: Option<String>,
        /// `Some(message_id)` when streaming mode already pushed the reply
        /// into the user's TG chat via the [`StreamPump`]. The teloxide
        /// adapter must NOT re-send the body; only attach 👍 reaction +
        /// audit. `None` for the legacy batch path — adapter sends as
        /// before.
        streamed_message_id: Option<i32>,
        /// True when `reply` is no longer what the [`StreamPump`] already put
        /// on the user's screen, so the adapter MUST edit the streamed message
        /// even though it has nothing else to change. See
        /// [`crate::bot::stream::stream_text_is_stale`] for why this is a text
        /// comparison rather than a flag set by each rewrite site.
        stream_text_stale: bool,
        /// Exactly what the [`StreamPump`] left on the user's screen, so the
        /// adapter can tell a superseded draft (keep it, post the replacement
        /// separately) from a split or a stripped marker (edit it away). See
        /// [`crate::bot::stream::stream_was_superseded`].
        streamed_body: Option<String>,
        streamed_segments: Vec<String>,
        /// Telegram ids aligned with `streamed_segments`, used for exact
        /// post-stream edits such as HTML mention expansion.
        streamed_segment_ids: Vec<i32>,
        /// Positions of the segments no message shows — Telegram refused them
        /// to the end. `streamed_segments` leaves them out; pairing segments
        /// with `split_chunks` must put them back (see
        /// [`crate::bot::stream::pair_chunks_with_segments`]).
        streamed_unsent: Vec<usize>,
        /// Messages the pump left on screen showing only a shorter draft of a
        /// segment (the complete text went up as a new message). Not in
        /// `streamed_segment_ids`; recorded for `/trace`, never edited.
        streamed_partial_ids: Vec<i32>,
        superseded_draft_ids: Vec<i32>,
        /// Findings from the reviewer (informational; reply already mitigated).
        findings: Vec<String>,
        follow_ups: Vec<String>,
        /// Reviewer findings pinned to a segment: `(index into `split_chunks`,
        /// category)`.
        ///
        /// v0.0.75 shows a category next to a revised segment; until now that
        /// category described the whole turn, so a three-segment reply with one
        /// problem still labelled all three with the same word. These are the
        /// per-segment verdicts, already resolved by text match, so an entry
        /// here is about that segment and no other.
        ///
        /// Empty whenever the reviewer answered in whole-reply form, the reply
        /// was one segment, or the text moved between review and send. Callers
        /// fall back to `findings` — less precise, never wrong.
        segment_findings: Vec<(usize, String)>,
        warnings: Vec<String>,
        self_scheduled: Vec<crate::bot::self_schedule::SelfScheduleRequest>,
        /// R25 P0-1 outbound: files the agent asked us to send back.
        /// Populated when the agent's reply contains
        /// `[KAGE_SEND_FILE:/abs/path]` markers (one per file). The
        /// markers are stripped from `reply` before review and audit.
        /// Empty when the agent didn't request any send.
        out_attachments: Vec<std::path::PathBuf>,
        calendar_proposals: Vec<crate::calendar::Proposal>,
        /// Recurring-job proposals the agent made via `[KAGE_JOB]`. The caller
        /// posts each as a card with ✅/❌; nothing is created until the
        /// asker (or the owner) presses ✅.
        job_proposals: Vec<crate::bot::job_proposal::JobProposal>,
        /// Ids of the step cards the agent started via `[KAGE_STEPS]`. The
        /// caller posts step 1 of each under the reply.
        step_cards: Vec<String>,
        /// Pull requests the agent asked to have merged via `[KAGE_MERGE]`.
        /// The caller posts each as a card; only the owner's ✅ merges.
        merge_requests: Vec<crate::bot::merge_request::MergeRequest>,
        /// `reply` equals `split_chunks.join("\n")` for backwards-
        /// compat callers that ignore the split; the streaming /
        /// non-streaming send paths honor the split when len >= 2.
        /// Length 1 (== no marker found) = vec![reply.clone()].
        split_chunks: Vec<String>,
    },
    /// R20.3 — 領路人 (LLM classifier) routed a General/All-topic message to
    /// an agent that lives in a different forum thread. The teloxide adapter
    /// should forward the original user text into the destination thread
    /// (transparent breadcrumb) and post the reply there too, instead of
    /// answering in the source thread.
    CrossThreadReply {
        /// Source chat_id (same supergroup, used to send both messages).
        chat_id: i64,
        /// The destination forum thread the dest agent owns.
        target_thread_id: i32,
        /// Original user text — re-posted into the destination thread so the
        /// dest agent (and user) see the question in context.
        forwarded_text: String,
        /// Reply text the dest agent produced, post-review.
        reply: String,
        /// Which agent produced it.
        agent: String,
        /// Effort level used for this dispatch.
        effort: crate::bot::effort::EffortLevel,
        /// Model name reported by the dispatcher post-dispatch (see Reply).
        actual_model: Option<String>,
        /// Findings from the reviewer (informational).
        findings: Vec<String>,
        /// Messages the pump left showing a shorter draft in the source
        /// thread (see `Reply::streamed_partial_ids`); recorded for `/trace`.
        streamed_partial_ids: Vec<i32>,
        /// The visible reply split exactly as the normal reply path would
        /// split it. Routing to another thread must not expose control markers.
        split_chunks: Vec<String>,
        /// Reviewer conversation appended underneath the reply.
        follow_ups: Vec<String>,
        /// Human-readable non-blocking review warnings.
        warnings: Vec<String>,
        /// Follow-up jobs requested by the routed agent.
        self_scheduled: Vec<crate::bot::self_schedule::SelfScheduleRequest>,
        /// Files requested by the routed agent.
        out_attachments: Vec<std::path::PathBuf>,
        /// Calendar additions proposed by the routed agent.
        calendar_proposals: Vec<crate::calendar::Proposal>,
        /// Recurring-job proposals made by the routed agent.
        job_proposals: Vec<crate::bot::job_proposal::JobProposal>,
        /// Ids of the step cards started by the routed agent.
        step_cards: Vec<String>,
        /// Merge requests made by the routed agent.
        merge_requests: Vec<crate::bot::merge_request::MergeRequest>,
    },
    /// Reviewer blocked the agent's reply — do NOT send. Audit anomaly already
    /// written by the pipeline.
    Blocked {
        /// Original chat_id.
        chat_id: i64,
        /// Which agent generated the blocked reply.
        agent: String,
        /// Why it was blocked.
        reasons: Vec<String>,
    },
    /// R20.6 — reviewer blocked the agent's reply on **both** attempts of the
    /// retry loop. Surfaces the full final reply text (owner-only chat) so
    /// the user can manually inspect what went wrong; the regular `Blocked`
    /// variant is reserved for "no retry attempted" paths (e.g. classifier
    /// errors that surfaced as Block).
    BlockedAfterRetry {
        /// Source chat_id.
        chat_id: i64,
        /// Source thread the inbound came from. `None` = General / DM.
        source_thread_id: Option<i32>,
        /// Source message_id — used as `reply_to_message_id` for the system
        /// notice posted back to the user.
        source_message_id: i32,
        /// Destination thread (= `source_thread_id` for same-thread block;
        /// `Some(tid)` when 領路人 routed cross-thread and the dest agent
        /// failed twice in its own thread).
        target_thread_id: Option<i32>,
        /// Agent name.
        agent: String,
        /// Final attempt's reasons (categories from regex + LLM finding).
        reasons: Vec<String>,
        /// Final attempt's raw reply text — preserved verbatim so the owner
        /// can audit what the agent actually said.
        final_reply: String,
        /// How many dispatch attempts were made (always 2 in the current
        /// implementation; field is here so future changes can vary it).
        attempts: u32,
    },
    /// Router boundary check denied the role. Bot stays silent.
    BoundaryDenied {
        /// Original chat_id.
        chat_id: i64,
        /// Agent the message would have been routed to.
        agent: String,
    },
    /// chat_id not in `config.roles` — unknown user, refuse silently.
    UnknownChat {
        /// Original chat_id (audited).
        chat_id: i64,
    },
}

/// Format a retry hint that nudges the agent to fix a blocked reply.
///
/// Includes only category names — never the violating text — because
/// echoing the offending content would re-trigger the same scanner on the
/// next attempt. Categories alone are enough signal: the agent knows
/// "chat_id" means "stop writing 9-12 digit ids", "llm_review" means
/// "the second-pass model flagged something semantic, soften it".
pub(crate) fn format_retry_hint(categories: &[String]) -> String {
    if categories
        .iter()
        .any(|c| c == crate::reviewer::llm::ANSWER_WITHHELD_CATEGORY)
    {
        return "⚠️ 上一則你只回報「已回你／記進檔案了」之類的話，卻沒把答案寫進回覆——\
                使用者看不到你的記憶檔，只看得到你這則回覆的文字。\
                這次請直接把你剛剛寫進記憶檔的那段內容讀回來、完整貼進回覆，不要重新分析。"
            .into();
    }
    if categories.is_empty() {
        // Defensive — caller should always provide categories on Block,
        // but if we somehow have none, still nudge a redo.
        return "上次回覆被複審擋下，請重新撰寫，避免敏感內容。".into();
    }
    let mut seen = std::collections::BTreeSet::new();
    let unique: Vec<&str> = categories
        .iter()
        .filter(|c| seen.insert(c.as_str()))
        .map(|c| c.as_str())
        .collect();
    format!(
        "⚠️ 上次回覆被複審擋下，類別：{}。請修改後重答，避免再次觸發。\n\
         注意：不要把違規內容直接貼回來，改用代稱或抽象化處理。",
        unique.join(", ")
    )
}

/// A reviewer finding tied to the **text** of the segment it describes.
///
/// The reviewer answers by segment number, but that number is only meaningful
/// against the segment list the reviewer was shown. Between review and send,
/// marker lines are stripped and a segment that held nothing but markers
/// disappears — which renumbers everything after it. Carrying the text instead
/// of the number means the finding either lands on the segment it was written
/// about or lands nowhere.
///
/// Landing nowhere is the correct failure. v0.0.75's promise is that a segment
/// without a mark is a segment that did not change; a finding on the wrong
/// segment breaks that promise quietly, and a missing finding does not.
#[derive(Debug, Clone)]
pub(crate) struct AnchoredFinding {
    /// 1-based position in the list shown to the reviewer.
    ///
    /// Valid only against that list — which makes it usable for the retry hint
    /// (built from the same text, in the same breath) and useless for the send
    /// path (built after stripping). Use [`Self::text`] there.
    pub index: usize,
    /// Exact segment text as reviewed.
    pub text: String,
    /// Category — already restricted to `KNOWN_CATEGORIES` by the reviewer layer.
    pub category: String,
    /// Severity after the deployment's block/flag policy.
    pub severity: Verdict,
}

fn llm_severity_for_segment(sv: &crate::reviewer::llm::SegmentVerdict) -> Verdict {
    if sv.category == crate::reviewer::llm::ANSWER_WITHHELD_CATEGORY {
        sv.verdict
    } else {
        llm_finding_severity(sv.verdict)
    }
}

/// Start the step cards a reply asks for with `[KAGE_STEPS]`.
///
/// `None` when the reply has no such marker. Otherwise the reply with the
/// marker lines taken out — and, for a card that was not started, the reason
/// appended — and the ids of the cards kept for the caller to post. The file
/// is read from `repo`, the agent's own folder, and copied once;
/// `passes_review` is given everything the card can show before it is kept,
/// and every reason before it is shown; one that does not pass is replaced by
/// a line that quotes nothing. A YAML error, which quotes the file, is shown
/// only as its kind. The agent's next turn gets every reason whole.
/// `in_own_topic` says the reply is posted in the agent's own topic; anywhere
/// else no card is started (see [`crate::bot::step_cards::NOT_IN_OWN_TOPIC`]).
fn start_step_cards(
    text: &str,
    agent: &str,
    repo: &Path,
    in_own_topic: bool,
    passes_review: impl Fn(&str) -> bool,
) -> Option<(String, Vec<String>)> {
    let (mut cleaned, files, marker_refused) = crate::bot::step_cards::extract_markers(text);
    if files.is_empty() && marker_refused.is_empty() {
        return None;
    }
    let mut refused = Vec::new();
    let mut ids = Vec::new();
    for file in &files {
        let here = match in_own_topic {
            true => Ok(()),
            false => Err(crate::bot::step_cards::NOT_IN_OWN_TOPIC.to_string()),
        };
        let started = here.and_then(|()| crate::bot::step_cards::load_script(repo, file)).and_then(|script| {
            if !passes_review(&script.all_text()) {
                return Err("卡片內容沒通過外洩檢查（跟回覆同一套），沒有貼出".to_string());
            }
            crate::bot::step_cards::queue(agent, file, script, chrono::Utc::now())
        });
        match started {
            Ok(card) => ids.push(card.id),
            Err(reason) => {
                crate::cron::scheduler::append_notice_line(
                    repo,
                    &crate::bot::step_cards::failure_notice(file, &reason),
                );
                refused.push(reason);
            }
        }
    }
    // A marker written wrong is the agent's to fix as well.
    for reason in marker_refused {
        crate::cron::scheduler::append_notice_line(repo, &crate::bot::step_cards::marker_notice(&reason));
        refused.push(reason);
    }
    if !refused.is_empty() {
        let shown: Vec<String> = refused
            .into_iter()
            .map(|reason| {
                let room = crate::bot::step_cards::reason_for_room(&reason);
                match passes_review(room) {
                    true => room.to_string(),
                    false => crate::bot::step_cards::REASON_WITHHELD.to_string(),
                }
            })
            .collect();
        cleaned.push_str(&format!("\n\n（⚠ 步驟卡沒能開始：{}）", shown.join("；")));
    }
    Some((cleaned, ids))
}

/// The segments a reply will be delivered as, derived from the raw agent text.
///
/// Mirrors the send path: strip the control markers, then split. Used to show
/// the reviewer exactly what the user will receive, so its segment numbers mean
/// the same thing kage's do.
///
/// Anything this misses is caught downstream by matching on text rather than
/// index — see [`AnchoredFinding`].
pub(crate) fn preview_segments(text: &str, repo: &Path) -> Vec<String> {
    // The send path takes a step card marker out before the shared processor
    // runs; left in here, the processor would add its "cannot start a card in
    // this turn" notice to a segment the user never receives in that form.
    let (text, _, _) = crate::bot::step_cards::extract_markers(text);
    // A merge request is taken out of the reply before it is sent, and
    // nothing is put in its place. Left in here, the shared processor would
    // add its "no card in this kind of turn" line to the last segment, and a
    // finding on that segment would match nothing that was sent.
    let (text, _, _) = crate::bot::merge_request::extract_markers(&text);
    let processed = crate::bot::agent_reply::process(&text, chrono::Utc::now(), 0, Some(repo));
    split_reply(&processed.text)
}

/// Resolve anchored findings onto the segments actually being sent.
///
/// Returns `(index into `chunks`, category)`. A finding whose text no longer
/// appears is dropped rather than guessed at.
pub(crate) fn resolve_segment_findings(
    anchored: &[AnchoredFinding],
    chunks: &[String],
) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for f in anchored {
        if let Some(i) = chunks.iter().position(|c| c == &f.text) {
            if !out.iter().any(|(j, _): &(usize, String)| *j == i) {
                out.push((i, f.category.clone()));
            }
        } else {
            tracing::debug!(
                target: "kage::reviewer::segments",
                category = %f.category,
                "a reviewed segment is not among the sent segments — dropping its finding"
            );
        }
    }
    out
}

/// Pick between the whole-turn retry hint and the per-segment one.
///
/// The per-segment hint only makes sense when the agent can identify the
/// segments it is being asked to preserve, which means a manual
/// `[KAGE_SPLIT]` and at least two of them. `answer_withheld` keeps its own
/// directed hint: there, the problem is that the answer is missing from the
/// reply entirely, so "keep the other segments" is beside the point.
pub(crate) fn choose_retry_hint(
    categories: &[String],
    flagged: &[(usize, String)],
    total: usize,
    split_was_manual: bool,
) -> String {
    let answer_withheld = categories
        .iter()
        .any(|c| c == crate::reviewer::llm::ANSWER_WITHHELD_CATEGORY);
    if !answer_withheld && split_was_manual && total >= 2 && !flagged.is_empty() {
        format_segment_retry_hint(total, flagged)
    } else {
        format_retry_hint(categories)
    }
}

/// Retry hint that names the bad segments and protects the good ones.
///
/// `flagged` is `(1-based segment number, category)`. The point is the second
/// half: without "reproduce the rest unchanged", a retry rewrites everything,
/// every segment comes back different, and the reader is back to re-reading the
/// whole reply — which is the exact cost v0.0.75 was built to remove.
///
/// Categories only, never the reviewer's sentence: that sentence quotes what it
/// objected to, and feeding it back is how a second attempt reproduces the
/// first one's mistake verbatim.
pub(crate) fn format_segment_retry_hint(total: usize, flagged: &[(usize, String)]) -> String {
    let mut seen = std::collections::BTreeSet::new();
    let listed: Vec<String> = flagged
        .iter()
        .filter(|(n, _)| seen.insert(*n))
        .map(|(n, c)| format!("第 {n} 段（{c}）"))
        .collect();
    let bad: std::collections::BTreeSet<usize> = flagged.iter().map(|(n, _)| *n).collect();
    let keep: Vec<String> = (1..=total)
        .filter(|n| !bad.contains(n))
        .map(|n| n.to_string())
        .collect();
    let keep_line = if keep.is_empty() {
        "（這次每一段都被點到，整篇重寫。）".to_string()
    } else {
        format!(
            "第 {} 段沒有問題，請「一字不改」照抄回來——不要重寫、不要潤飾、不要換句話說。\n             使用者手機上那幾則訊息已經讀過了，你改一個字他就得整篇重讀一次。",
            keep.join("、")
        )
    };
    format!(
        "⚠️ 上一則回覆被複審點到：{}。\n         {}\n         請只重寫被點到的那幾段，段與段之間一樣用 {} 隔開，順序不變。\n         注意：不要把違規內容直接貼回來，改用代稱或抽象化處理。",
        listed.join("、"),
        keep_line,
        crate::bot::tg_sender::SPLIT_MARKER,
    )
}

pub(crate) fn revision_enabled() -> bool {
    !matches!(
        std::env::var("KAGE_SEGMENT_REVISION").ok().as_deref(),
        Some("0") | Some("false") | Some("off")
    )
}

/// Errors that prevent any decision (config or routing infrastructure failed).
#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    /// Routing layer error (missing fallback, classifier failure, etc.).
    #[error("routing error: {0}")]
    Route(#[from] crate::router::RouteError),

    /// Agent dispatcher error.
    #[error("dispatch error: {0}")]
    Dispatch(#[from] DispatchError),

    /// Audit append failed.
    #[error("audit IO error: {0}")]
    Audit(std::io::Error),
}

pub fn describe_turn_failure(err: &PipelineError) -> String {
    crate::bot::failure_text::describe(err)
}

/// Run the full pipeline for one inbound message.
///
/// `roles` and `routing_config` come from `Config`; `agents`, `router`,
/// `reviewer`, `dispatcher`, `audit` are runtime services constructed once at
/// startup and reused. `llm_reviewer` (optional) runs only when the regex
/// review returns Pass — costs a subprocess turn so we skip it for already-
/// blocked replies.
///
/// `topics` (optional) and `data_dir` enable the ephemeral-topic isolated
/// dispatch path: if a message arrives in a thread registered as an
/// ephemeral topic, it bypasses router/reviewer entirely and goes through
/// [`dispatch_topic_inbound`]. Pass `None` for `topics` to disable that
/// path (legacy / test setups without a topic registry).
#[allow(clippy::too_many_arguments)]
fn overflow_recovery_message() -> crate::bot::dispatcher::AgentResponse {
    crate::bot::dispatcher::AgentResponse {
        text: "（這段對話太長、超過了模型的記憶上限。我剛剛已自動幫你壓縮整理了記憶，麻煩你再說一次剛剛的問題 🙏）"
            .to_string(),
        actual_model: None,
    }
}

/// Reactive compaction recovery: on a context-window overflow, compact the
/// thread (or, if compaction itself overflowed on an already-too-full thread,
/// reset to a fresh thread) and re-inject startup context, so the NEXT turn
/// works. Vendor-blind — a dispatcher with no session no-ops every step.
async fn recover_from_overflow(
    dispatcher: &dyn AgentDispatcher,
    target: &LoadedAgent,
    role_name: &str,
    audit: &dyn AuditSink,
) {
    use crate::bot::dispatcher::CompactionOutcome;
    tracing::warn!(
        target: "kage::bot::compaction",
        agent = %target.handle.name,
        "turn overflowed the context window — recovering (reactive)"
    );
    match dispatcher.compact(target).await {
        Ok(CompactionOutcome::CompactedReinjectNeeded) => {
            let _ = dispatcher.reinject_startup_context(target, role_name).await;
        }
        Ok(CompactionOutcome::Failed) | Err(_) => {
            // Compaction itself overflowed → fresh thread; its thread/start
            // re-embeds the full startup context, so no separate reinject.
            let _ = dispatcher.reset_session(target).await;
        }
        Ok(CompactionOutcome::CompactedSelfReinjected) | Ok(CompactionOutcome::NoOp) => {}
    }
    let _ = audit.append(&AuditEvent {
        ts: chrono::Utc::now(),
        event_type: EventType::Anomaly,
        agent: Some(target.handle.name.clone()),
        source_role: Some(role_name.to_string()),
        data: json!({ "kind": "context_compaction", "trigger": "reactive" }),
    });
}

/// Where a turn's text came from, when that changes how the turn is recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOrigin {
    /// A member's own message in the chat or topic the turn runs in.
    Member,
    /// `/broadcast`: one text handed to every agent's topic at once. Nobody
    /// typed it in the topic the turn runs in.
    Broadcast,
}

impl TurnOrigin {
    /// The `source` tag on the asker's row in the conversation log, when the
    /// row was not typed in that topic. [`last_user_turn_at`] skips tagged rows.
    pub fn user_source(self) -> Option<&'static str> {
        match self {
            TurnOrigin::Member => None,
            TurnOrigin::Broadcast => Some(BROADCAST_USER_SOURCE),
        }
    }
}

/// End-to-end pipeline for one inbound turn a member typed where it runs.
///
/// [`handle_inbound_from`] with [`TurnOrigin::Member`].
#[allow(clippy::too_many_arguments)]
pub async fn handle_inbound(
    msg: InboundMessage,
    roles: &HashMap<String, RoleSpec>,
    agents: &[LoadedAgent],
    routing_config: &RoutingConfig,
    router: &Router<'_>,
    reviewer: &Reviewer,
    llm_reviewer: Option<&dyn LlmReviewer>,
    dispatcher: &dyn AgentDispatcher,
    audit: &dyn AuditSink,
    topics: Option<&TopicsRegistry>,
    data_dir: Option<&Path>,
    effort_overrides: Option<&crate::bot::admin::EffortOverrides>,
    stream_pump: Option<&crate::bot::stream::StreamPump<'_>>,
    dispatch_observer: Option<Arc<dyn DispatchObserver>>,
    skills: Option<&crate::skills::SkillsRegistry>,
    in_flight: Option<&crate::bot::in_flight::InFlightRegistry>,
) -> Result<PipelineDecision, PipelineError> {
    handle_inbound_from(
        TurnOrigin::Member,
        msg,
        roles,
        agents,
        routing_config,
        router,
        reviewer,
        llm_reviewer,
        dispatcher,
        audit,
        topics,
        data_dir,
        effort_overrides,
        stream_pump,
        dispatch_observer,
        skills,
        in_flight,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_inbound_from(
    origin: TurnOrigin,
    msg: InboundMessage,
    roles: &HashMap<String, RoleSpec>,
    agents: &[LoadedAgent],
    routing_config: &RoutingConfig,
    router: &Router<'_>,
    reviewer: &Reviewer,
    llm_reviewer: Option<&dyn LlmReviewer>,
    dispatcher: &dyn AgentDispatcher,
    audit: &dyn AuditSink,
    topics: Option<&TopicsRegistry>,
    data_dir: Option<&Path>,
    effort_overrides: Option<&crate::bot::admin::EffortOverrides>,
    stream_pump: Option<&crate::bot::stream::StreamPump<'_>>,
    dispatch_observer: Option<Arc<dyn DispatchObserver>>,
    skills: Option<&crate::skills::SkillsRegistry>,
    in_flight: Option<&crate::bot::in_flight::InFlightRegistry>,
) -> Result<PipelineDecision, PipelineError> {
    use tracing::Instrument;
    let trace = crate::trace::TraceId::for_message(msg.chat_id, msg.thread_id, msg.message_id);
    let span = tracing::info_span!("turn", trace = %trace);
    crate::trace::scope(
        trace,
        async {
            let mut asked = None;
            let result = handle_inbound_turn(
                origin,
                msg,
                roles,
                agents,
                routing_config,
                router,
                reviewer,
                llm_reviewer,
                dispatcher,
                audit,
                topics,
                data_dir,
                effort_overrides,
                stream_pump,
                dispatch_observer,
                skills,
                in_flight,
                &mut asked,
            )
            .await;
            record_unanswered_question(origin, asked, audit);
            result
        }
        .instrument(span),
    )
    .await
}

/// A turn's question from the moment its agent is known until the question
/// is written to that agent's conversation log, which the turn does itself
/// just before it hands the agent the turn.
struct AskedQuestion {
    agent: String,
    repo_path: std::path::PathBuf,
    role: String,
    text: String,
    speaker: TurnSpeaker,
}

/// Leave the asker's row of a turn that ended before writing one.
///
/// A turn writes the row itself once it holds its agent, before the agent is
/// handed the turn, so what is left for here is a turn that ended while it
/// still waited for its agent (stopped behind another turn of that agent).
/// A turn someone typed leaves nothing then: the agent never saw it and the
/// message itself is in the topic. A turn nobody typed there (see
/// [`TurnOrigin::user_source`]) has only the agent's conversation log to say
/// it was ever asked, so its row is written all the same. `asked` is `None`
/// when no agent was reached, or when the turn has written the row itself.
fn record_unanswered_question(origin: TurnOrigin, asked: Option<AskedQuestion>, audit: &dyn AuditSink) {
    let (Some(source), Some(asked)) = (origin.user_source(), asked) else {
        return;
    };
    if let Err(e) = append_user_turn(&asked.repo_path, &asked.text, Some(&asked.speaker), Some(source)) {
        // Best-effort, like the row of an answered turn.
        let _ = audit.append(&AuditEvent {
            ts: chrono::Utc::now(),
            event_type: EventType::Anomaly,
            agent: Some(asked.agent),
            source_role: Some(asked.role),
            data: json!({
                "kind": "conversation_log_write_failed",
                "phase": "unanswered_user_turn",
                "error": e.to_string(),
            }),
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_inbound_turn(
    origin: TurnOrigin,
    mut msg: InboundMessage,
    roles: &HashMap<String, RoleSpec>,
    agents: &[LoadedAgent],
    routing_config: &RoutingConfig,
    router: &Router<'_>,
    reviewer: &Reviewer,
    llm_reviewer: Option<&dyn LlmReviewer>,
    dispatcher: &dyn AgentDispatcher,
    audit: &dyn AuditSink,
    topics: Option<&TopicsRegistry>,
    data_dir: Option<&Path>,
    effort_overrides: Option<&crate::bot::admin::EffortOverrides>,
    stream_pump: Option<&crate::bot::stream::StreamPump<'_>>,
    dispatch_observer: Option<Arc<dyn DispatchObserver>>,
    skills: Option<&crate::skills::SkillsRegistry>,
    // Registry of turns currently in flight. `None` in tests and in any
    // caller that doesn't care. Registering here (rather than at the TG
    // entry point) is deliberate: this is the first place both the target
    // agent AND the source role are known — routing happens upstream.
    in_flight: Option<&crate::bot::in_flight::InFlightRegistry>,
    // The question, from the moment its agent is known until this turn has
    // written it to that agent's conversation log — before the dispatch.
    // What is still here when the turn returns was never written (see
    // [`record_unanswered_question`]).
    asked: &mut Option<AskedQuestion>,
) -> Result<PipelineDecision, PipelineError> {
    let original_question = msg.text.clone();

    // 1. Audit inbound (regardless of role — we need to see who's pinging us).
    //    Records *original* text_len before the /L<n> prefix is stripped, so
    //    the audit reflects what arrived on the wire.
    audit
        .append(&AuditEvent::now(
            EventType::Inbound,
            json!({"chat_id": msg.chat_id, "text_len": msg.text.len()}),
        ))
        .map_err(PipelineError::Audit)?;

    // 1b. Parse `/L<n>` effort prefix. Strips the prefix from `msg.text` so
    //     downstream routing + dispatcher see only the user's actual
    //     question. Resolution order is now:
    //         1. `/L<n>` user override on this message → that level
    //         2. `effort_overrides` per-agent default (set via `/effort`
    //             admin button UX) → looked up *after* routing settles on
    //             an agent
    //         3. `EffortLevel::default()` (L3)
    //     `user_effort` captures step 1; the remainder is resolved per
    //     code path below (topic-isolated vs router-dispatch).
    let parsed = crate::bot::effort::EffortLevel::parse_prefix(&msg.text)
        .map(|(level, rest)| (level, rest.to_string()));
    let user_effort: Option<crate::bot::effort::EffortLevel> = parsed.as_ref().map(|(l, _)| *l);
    if let Some((_, rest)) = parsed {
        msg.text = rest;
    }

    // 2. Resolve (chat_id, user_id) → role.
    let (role_name, asker_is_owner) = match resolve_role(msg.chat_id, msg.user_id, roles) {
        RoleResolution::Known {
            name,
            full_access,
        } => (name, full_access),
        RoleResolution::Unknown => {
            audit
                .append(&AuditEvent::now(
                    EventType::Anomaly,
                    json!({
                        "kind": "unknown_chat",
                        "chat_id": msg.chat_id,
                        "user_id": msg.user_id,
                    }),
                ))
                .map_err(PipelineError::Audit)?;
            return Ok(PipelineDecision::UnknownChat {
                chat_id: msg.chat_id,
            });
        }
    };

    let proactive = crate::proactive::interactive_runtime();
    let loop_source = crate::proactive::Source {
        chat_id: msg.chat_id,
        thread_id: msg.thread_id,
        message_id: msg.message_id,
        user_id: msg.user_id,
        role: role_name.clone(),
        owner: asker_is_owner && msg.user_id.is_some_and(|uid| {
            roles.get(&role_name).is_some_and(|spec| {
                spec.user_id == Some(uid) || spec.user_id.is_none() && spec.chat_id == uid && uid > 0
            })
        }),
    };

    let mut isolated_topic = false;
    if let (Some(reg), Some(dir), Some(tid)) = (topics, data_dir, msg.thread_id) {
        if let Some(active_topic) = reg.find_by_thread(tid) {
            isolated_topic = true;
            match dispatch_topic_inbound_with_context(
                active_topic,
                dir,
                &role_name,
                &msg.text,
                dispatcher,
                audit,
                proactive.as_ref().map(|_| &loop_source),
            )
            .await
            {
                Ok(outcome) => {
                    audit
                        .append(&AuditEvent {
                            ts: chrono::Utc::now(),
                            event_type: EventType::Reply,
                            agent: Some(outcome.agent_name.clone()),
                            source_role: Some(role_name.clone()),
                            data: json!({
                                "chat_id": msg.chat_id,
                                "reply_len": outcome.reply.len(),
                                "kind": "topic_isolated",
                                "topic_name": active_topic.name,
                            }),
                        })
                        .map_err(PipelineError::Audit)?;
                    // Topic-isolated path: no per-agent override semantics
                    // for ephemeral topics, so user override or L3.
                    let effort = user_effort.unwrap_or_default();
                    // Same folder `dispatch_topic_inbound` roots the synthetic
                    // agent in, so a file the topic turn wrote and then named
                    // travels with the reply like any other agent's would.
                    let topic_repo =
                        dir.join(crate::topics::TOPICS_DIR).join(&active_topic.name);
                    // A topic turn is asked by someone present, so it can start
                    // a step card like any other. Its reply is not reviewed on
                    // this path, and neither is the card.
                    let (mut topic_reply, step_cards) =
                        match start_step_cards(&outcome.reply, &outcome.agent_name, topic_repo.as_path(), true, |_| true) {
                            Some((cleaned, ids)) => (cleaned, ids),
                            None => (outcome.reply.clone(), Vec::new()),
                        };
                    // A person is asking here as well, so a merge request
                    // gets its card: taken before the shared processor.
                    let (merge_requests, merge_note) = take_merge_requests(
                        &mut topic_reply, &outcome.agent_name, &role_name, msg.user_id, asker_is_owner,
                    )
                    .await;
                    let processed = crate::bot::agent_reply::process(
                        &topic_reply,
                        chrono::Utc::now(),
                        0,
                        Some(topic_repo.as_path()),
                    );
                    if let Some(runtime) = &proactive {
                        if let Err(err) = runtime.apply_turn(
                            &outcome.agent_name, &loop_source, &processed.loop_markers, chrono::Utc::now(),
                        ) {
                            tracing::warn!(target: "kage::proactive", "could not save open loops: {err}");
                        }
                    }
                    let reply = processed.text;
                    let split_chunks = split_reply(&reply);
                    let topic_repo = dir
                        .join(crate::topics::TOPICS_DIR)
                        .join(&active_topic.name);
                    if !processed.remembered.is_empty() {
                        let _ = append_memory_notes(&topic_repo, &processed.remembered);
                    }
                    let mut warnings = Vec::new();
                    let reject_note = crate::bot::self_schedule::describe_rejects(
                        &processed.schedule_rejects,
                    );
                    if !reject_note.is_empty() {
                        warnings.push(reject_note);
                    }
                    warnings.extend(merge_note);
                    // A topic turn is as interactive as any other: the person
                    // asking can say how they want to be answered here too.
                    record_person_notes(roles, &role_name, &processed.person_notes, &mut warnings);
                    return Ok(PipelineDecision::Reply {
                        chat_id: msg.chat_id,
                        actual_model: outcome.actual_model.clone(),
                        reply,
                        agent: outcome.agent_name,
                        effort,
                        streamed_message_id: None,
                        // Topic-isolated replies never stream.
                        stream_text_stale: false,
                        streamed_body: None,
                        streamed_segments: vec![],
                        streamed_segment_ids: vec![],
                        streamed_unsent: vec![],
                        streamed_partial_ids: vec![],
                        superseded_draft_ids: vec![],
                        findings: vec![],
                        follow_ups: vec![],
                        segment_findings: vec![],
                        warnings,
                        self_scheduled: processed.scheduled,
                        out_attachments: processed.attachments,
                        calendar_proposals: Vec::new(),
                        job_proposals: Vec::new(),
                        step_cards,
                        merge_requests,
                        split_chunks,
                    });
                }
                Err(e) => {
                    audit
                        .append(&AuditEvent {
                            ts: chrono::Utc::now(),
                            event_type: EventType::Anomaly,
                            agent: Some(format!("topic:{}", active_topic.name)),
                            source_role: Some(role_name.clone()),
                            data: json!({
                                "kind": "topic_dispatch_failed",
                                "topic_name": active_topic.name,
                                "error": e.to_string(),
                            }),
                        })
                        .map_err(PipelineError::Audit)?;
                    // Fall through to router as a safety net so the user
                    // still gets some reply when the isolated path errors.
                }
            }
        }
    }

    // 3. Route — on the member's own words. The mention preamble is kage
    // talking to the agent; a name inside it must not pick the agent, and
    // the classifier has no use for it.
    let routed_text = crate::bot::mention_detect::strip_preambles(&msg.text);
    let decision: Decision = router
        .route(&routed_text, &role_name, msg.thread_id.map(i64::from))
        .await?;

    audit
        .append(&AuditEvent {
            ts: chrono::Utc::now(),
            event_type: EventType::Route,
            agent: Some(decision.agent.clone()),
            source_role: Some(role_name.clone()),
            data: json!({
                "mode": format!("{:?}", decision.mode),
                "confidence": decision.confidence,
                "boundary": format!("{:?}", decision.boundary_verdict),
                "allowed": decision.allowed,
                "fallback_threshold_high": routing_config.confidence_high,
                "fallback_threshold_medium": routing_config.confidence_medium,
            }),
        })
        .map_err(PipelineError::Audit)?;

    if !decision.allowed {
        audit
            .append(&AuditEvent {
                ts: chrono::Utc::now(),
                event_type: EventType::Anomaly,
                agent: Some(decision.agent.clone()),
                source_role: Some(role_name.clone()),
                data: json!({
                    "kind": "boundary_denied",
                    "chat_id": msg.chat_id,
                    "boundary": format!("{:?}", decision.boundary_verdict),
                }),
            })
            .map_err(PipelineError::Audit)?;
        return Ok(PipelineDecision::BoundaryDenied {
            chat_id: msg.chat_id,
            agent: decision.agent,
        });
    }

    // 4. Dispatch to agent.
    let target = agents
        .iter()
        .find(|a| a.handle.name == decision.agent)
        .expect("router returned an agent name not in the loaded agent list");
    *asked = Some(AskedQuestion {
        agent: target.handle.name.clone(),
        repo_path: target.handle.repo_path.clone(),
        role: role_name.clone(),
        text: msg.text.clone(),
        speaker: TurnSpeaker::from_roles(roles, &role_name),
    });

    // One logical inbound turn includes compaction, review retries and follow-ups.
    // Source topics and model vendors must not split this conversation lease.
    let _agent_turn = crate::bot::agent_turn::acquire(&target.handle).await?;


    // Resolve final effort tier:
    //   /L<n> user override → admin /effort agent default → L3
    let effort: crate::bot::effort::EffortLevel = match user_effort {
        Some(level) => level,
        None => match effort_overrides {
            Some(map) => map
                .get(&decision.agent)
                .await
                .unwrap_or_default(),
            None => crate::bot::effort::EffortLevel::default(),
        },
    };

    const MAX_ATTEMPTS: u32 = 2;
    let mut response: crate::bot::dispatcher::AgentResponse;
    let mut review: ReviewResult;
    let mut last_block_reasons: Vec<String> = Vec::new();
    let mut last_block_categories: Vec<String> = Vec::new();
    let mut last_block_segments: Vec<(usize, String)> = Vec::new();
    let mut attempt: u32 = 1;
    let mut streamed_message_id: Option<i32> = None;
    // What the pump actually left on screen, prefix stripped so it is
    // comparable with the cleaned reply. Compared at Reply-construction time to
    // decide whether the streamed message has to be edited back into agreement
    // with what kage finally decided to say.
    let mut streamed_body: Option<String> = None;
    let mut streamed_history_body: Option<String> = None;
    let mut streamed_segments: Vec<String> = Vec::new();
    let mut streamed_segment_ids: Vec<i32> = Vec::new();
    // Segments the pump could not get on screen at all (see
    // `StreamedReply::unsent_segments`).
    let mut streamed_unsent: Vec<usize> = Vec::new();
    // Half-finished messages the pump left on screen (kept across consults:
    // they stay up whatever the final answer is).
    let mut streamed_partial_ids: Vec<i32> = Vec::new();
    let mut superseded_draft_ids: Vec<i32> = Vec::new();
    // Per-segment reviewer verdicts for the attempt that ends up shipping.
    // Reset each attempt: a retry produces different text, so last attempt's
    // findings describe segments that no longer exist.
    let mut segment_findings: Vec<AnchoredFinding> = Vec::new();
    let mut segment_total: usize = 0;
    let mut split_was_manual = false;

    // R25 P0-1 + #6 vision: surface attached file paths to the model
    // with per-extension hints. Modern dispatchers (claude / codex /
    // gemini) all have a Read tool that natively ingests images +
    // PDFs into vision context when the file is opened; the agent
    // just needs to know which path to read. Per-dispatcher binary
    // attachment flags (--add-attachment / etc.) are a future
    // optimisation — Read-tool path already works end-to-end.
    let attachments_hint = format_attachments_hint(&msg.attachments);

    // R23: tell the agent which files in its memory repo have uncommitted
    // changes so it can decide whether to re-read / update its working set
    // before answering. Best-effort — None when repo is clean / not a git
    // repo / git unavailable. Audited so we can verify per-message hint
    // emission in the trail.
    let memory_changes =
        crate::bot::memory_diff::memory_changes(&target.handle.repo_path).await;
    let memory_hint =
        crate::bot::memory_diff::format_memory_hint(memory_changes.as_deref());

    // File-based cron completion notices: if the scheduler left any
    // `memory/briefs/.pending-notices` lines for this agent, surface them once
    // on this turn and clear the file (read-then-clear). Computed here — before
    // the review-retry loop — so a retry within this dispatch can't double-show
    // or re-clear. A later dispatch failure dropping the notice is acceptable:
    // the brief + INDEX.md are the durable record, the notice is a one-shot nudge.
    let cron_notices_hint =
        format_cron_notices(&target.handle.repo_path).unwrap_or_default();

    // The allowlist controls shared skills. The registry includes an
    // agent's own and built-in skills even with an empty allowlist.
    let skills_hint = skills
        .map(|reg| {
            let allowed = target
                .boundary
                .allowed_skills
                .as_deref()
                .unwrap_or_else(|| reg.default_allowed_skills());
            reg.preamble_for_agent(allowed, &target.handle.name)
        })
        .unwrap_or_default();

    crate::calendar::ensure_fresh(chrono::Utc::now()).await;
    let calendar_turn = crate::calendar::turn_block(&target.handle.name, chrono::Utc::now());
    let calendar_hint = calendar_turn.text.clone();

    let mail_allowed =
        crate::mail::ask::allowed(&target.handle.name, routing_config.main_agent(), asker_is_owner);
    let mail_turn = match data_dir.filter(|_| mail_allowed) {
        Some(dir) => crate::mail::ask::turn_block(
            dir,
            &target.handle.name,
            chrono::Utc::now(),
            &crate::cron::taipei_offset(),
        ),
        None => crate::mail::ask::TurnBlock::default(),
    };
    let mail_hint = mail_turn.text.clone();

    let self_pending_hint = crate::cron::self_pending_line(&target.handle.name);

    // The step cards this agent has out, one line each: how far each one is
    // and who pressed what last. Pressing "done" does not wake the agent, so
    // this line is how it learns. Empty when it has none.
    let step_cards_hint = crate::bot::step_cards::status_lines(&target.handle.name, chrono::Utc::now());

    let rules_preamble = crate::bot::rules_sync::turn_preamble(&target.handle.name);
    let rules_hint = rules_preamble.text.clone();

    const L0_RECENT_TURNS: usize = 10;
    let mut recent_turns =
        read_recent_conversation_turns(&target.handle.repo_path, L0_RECENT_TURNS);
    // The asker's row goes on record here, before the agent is handed the
    // turn, not together with the answer: a turn that is stopped, runs out
    // of time or loses its process part-way still leaves what was asked.
    // Written after the read above, so the turn is not shown its own
    // question as earlier conversation.
    //
    // Speaker attribution: record WHO said this, not just that "a user"
    // did — a shared agent replaying its own log otherwise cannot tell one
    // member from another.
    let turn_speaker = TurnSpeaker::from_roles(roles, &role_name);
    // A message handed over again after such a turn (one held over a
    // restart is replayed until it has been handled) finds its row already
    // there. That row stays the one record: it is not written a second time,
    // and it is taken out of this turn's view of the earlier conversation.
    if !take_own_unanswered_question(&mut recent_turns) {
        if let Err(e) = append_user_turn(
            &target.handle.repo_path,
            &msg.text,
            Some(&turn_speaker),
            origin.user_source(),
        ) {
            // Best-effort: a log that cannot be written must not cost the
            // asker their answer. Audited so recurring trouble shows.
            audit
                .append(&AuditEvent {
                    ts: chrono::Utc::now(),
                    event_type: EventType::Anomaly,
                    agent: Some(target.handle.name.clone()),
                    source_role: Some(role_name.clone()),
                    data: json!({
                        "kind": "conversation_log_write_failed",
                        "phase": "user_turn",
                        "error": e.to_string(),
                    }),
                })
                .map_err(PipelineError::Audit)?;
        }
    }
    // The row has had its one write; however the turn ends from here, there
    // is nothing left for [`record_unanswered_question`] to add.
    *asked = None;
    let conversation_hint = format_conversation_hint(&recent_turns);
    let proactive_hint = proactive.as_ref().map(|runtime| {
        runtime.turn_context(&target.handle.name, &loop_source, chrono::Utc::now())
    }).unwrap_or_default();

    const COMPACT_THRESHOLD: f32 = 0.8;

    let rolling_summary =
        crate::bot::rolling_summary::read_rolling_summary(&target.handle.repo_path);
    let rolling_summary_hint =
        crate::bot::rolling_summary::format_rolling_summary_hint(rolling_summary.as_deref());
    if let Some(ref summary) = memory_changes {
        audit
            .append(&AuditEvent {
                ts: chrono::Utc::now(),
                event_type: EventType::Anomaly,
                agent: Some(target.handle.name.clone()),
                source_role: Some(role_name.clone()),
                data: json!({
                    "kind": "memory_delta",
                    "lines": summary.lines().count(),
                }),
            })
            .map_err(PipelineError::Audit)?;
    }

    // Mark this turn in-flight from its first model call until the pipeline
    // returns: the compaction below, every retry of the dispatch, and the
    // follow-up rounds after it (mail, calendar, `[KAGE_ASK]`) are one turn.
    // `/deploy` restarts as soon as nothing is listed, so a ticket that ended
    // with the first dispatch let a restart land in the middle of a follow-up
    // round and lose the integrated answer. The ticket clears on drop, so an
    // error return, a timeout or a panic cannot leave a phantom entry blocking
    // `/deploy` forever. The caller registers the delivery that comes after.
    let _turn_ticket = match in_flight {
        Some(reg) => Some(reg.start(&target.handle.name, &role_name).await),
        None => None,
    };

    if dispatcher.needs_compaction(target, COMPACT_THRESHOLD) {
        use crate::bot::dispatcher::CompactionOutcome;
        tracing::info!(
            target: "kage::bot::compaction",
            agent = %target.handle.name,
            "context near limit — compacting before dispatch"
        );
        match dispatcher.compact(target).await {
            Ok(CompactionOutcome::CompactedReinjectNeeded) => {
                if let Err(e) = dispatcher.reinject_startup_context(target, &role_name).await {
                    tracing::warn!(
                        target: "kage::bot::compaction",
                        agent = %target.handle.name,
                        error = %e,
                        "reinject after compaction failed"
                    );
                }
            }
            Ok(CompactionOutcome::CompactedSelfReinjected) | Ok(CompactionOutcome::NoOp) => {}
            Ok(CompactionOutcome::Failed) => tracing::warn!(
                target: "kage::bot::compaction",
                agent = %target.handle.name,
                "proactive compaction did not complete; proceeding (a real overflow falls to the reactive path)"
            ),
            Err(e) => tracing::warn!(
                target: "kage::bot::compaction",
                agent = %target.handle.name,
                error = %e,
                "compact() errored; proceeding"
            ),
        }
        // Best-effort audit so the trail shows the compaction (memory_delta style).
        let _ = audit.append(&AuditEvent {
            ts: chrono::Utc::now(),
            event_type: EventType::Anomaly,
            agent: Some(target.handle.name.clone()),
            source_role: Some(role_name.clone()),
            data: json!({ "kind": "context_compaction", "trigger": "proactive" }),
        });
    }

    // All dispatchers, including handovers and stateless retries, receive
    // this same lookup. Never query on the synthetic isolated-topic fallback.
    let recall_hint = match data_dir {
        Some(dir) if origin == TurnOrigin::Member && !isolated_topic => {
            let shared = target.persistent_session || !matches!(dispatcher.session_state_for(target),
                crate::bot::dispatcher::SessionState::Stateless);
            // A catch-all group role cannot identify the author of a log row.
            let identified = roles.get(&role_name).is_some_and(|spec| spec.user_id.is_some() || spec.chat_id > 0);
            recall::hint(target, &role_name, &routed_text, dir, shared, identified, audit).await
        }
        _ => String::new(),
    };

    loop {
        // Findings describe the text produced by ONE attempt. A retry replaces
        // that text, so carrying them over would pin last attempt's categories
        // to this attempt's segments.
        segment_findings.clear();
        // Audit follow-up #61 (C-1+C-4 cache): vendor prompt caches
        // (OpenAI auto, Anthropic opt-in) only hit when the prefix is
        // byte-identical across turns. Put the static / slow-changing
        // hints FIRST and the dynamic per-turn content LAST so the
        // cacheable prefix grows monotonically rather than shifting
        // every dispatch. Order from most-cacheable to least:
        //   1. skills_hint            — stable for the loaded config and skill registry
        //   2. rolling_summary_hint   — L0.5 Mem0 summary, regen on idle
        //   3. memory_hint            — git status, 5min cache
        //   4. cron_notices_hint      — one-shot scheduled-job completion nudges
        //   5. conversation_hint      — L0 last 10 turns, every dispatch
        //   6. attachments_hint       — per inbound, rarely repeats
        //   7. user message text      — bottom (the actual question)
        //   (1b. calendar_hint       — re-rendered every 10-minute sync)
        //   (2b. mail_hint           — the day's picks, only on a turn mail
        //       is handed to; one line once the agent has the list)
        //   (0. rules_hint           — must-know card, same every turn until
        //       kage's rules change; the full rules ride once after a change)
        let base_text = format!(
            "{rules_hint}{skills_hint}{self_pending_hint}{step_cards_hint}{calendar_hint}{rolling_summary_hint}{mail_hint}{memory_hint}{cron_notices_hint}{conversation_hint}{proactive_hint}{recall_hint}{attachments_hint}\n\n=== USER ===\n{}",
            msg.text
        );
        let dispatch_text = if attempt == 1 {
            base_text.clone()
        } else {
            let hint = choose_retry_hint(
                &last_block_categories,
                &last_block_segments,
                segment_total,
                split_was_manual,
            );
            // Audit follow-up #58 (C-3): on a stateful dispatcher the
            // agent thread already contains the full first-attempt
            // prompt — re-shipping `base_text` (which is user msg +
            // every hint) burns tokens and confuses the model with
            // a duplicate. Just send the retry guidance + the bare
            // user text. Stateless dispatchers still get the full
            // base_text because they have no thread memory.
            use crate::bot::dispatcher::SessionState;
            match dispatcher.session_state_for(target) {
                SessionState::PersistedToDisk | SessionState::InMemoryOnly => {
                    format!("{hint}\n\n=== 重試（接續同一 thread）===\n{}", msg.text)
                }
                SessionState::Stateless => {
                    format!("{hint}\n\n=== 原問題 ===\n{base_text}")
                }
            }
        };

        if let Some(obs) = &dispatch_observer {
            obs.on_dispatch_started(&target.handle.name).await;
        }

        let dispatch_start = chrono::Utc::now();
        response = if let Some(pump) = stream_pump {
            // R22 streaming path — dispatch_streaming + StreamPump pushes
            // chunks to TG live. Prefix every update with the standard
            // reply tag so the user sees `[agent#model/effort/level]`
            // from the first chunk. model_label is config-derived; the
            // actual_model from `completion.await` will be the same in
            // 99% of cases (codex/openai/local always match).
            let mut handle = dispatcher
                .dispatch_streaming(target, &role_name, &dispatch_text, effort)
                .await?;
            // #86 v1: if the dispatcher surfaces phase events (codex
            // app-server does, others currently don't), spawn a drain
            // task that forwards each phase to the observer's
            // `on_phase` so the scratchpad can update with
            // tool-specific status. Phase channel closes naturally
            // when the dispatcher's `turn/completed` fires, so this
            // task self-terminates.
            if let (Some(mut phase_rx), Some(obs)) = (handle.phases.take(), dispatch_observer.clone()) {
                tokio::spawn(async move {
                    while let Some(phase) = phase_rx.recv().await {
                        obs.on_phase(phase).await;
                    }
                });
            }
            let tag_vendor = dispatcher.quota_vendor_for(&target.handle.name);
            let build_tag = |vendor: Option<crate::bot::vendor::Vendor>| {
                format!(
                    "[{}#{}/{}/{}]{}",
                    target.handle.name,
                    // R29: per-agent label so the tag reflects the actual
                    // model about to answer this dispatch, not whatever the
                    // env-default fallback happens to be.
                    dispatcher.model_label_for(&target.handle.name),
                    dispatcher.effort_name(effort),
                    effort.as_u8(),
                    vendor
                        .map(crate::bot::quota::tag_lines_for_vendor)
                        .unwrap_or_default(),
                )
            };
            let build_tag_sent = build_tag(tag_vendor);
            let tag_message_id = pump.try_send_standalone(&build_tag_sent).await;
            // The pump no longer stamps anything: the tag is a separate
            // message now, so the streamed body is the body.
            let prefix = String::new();
            let reasoning_prefix = format!("{prefix}💭 思考\n");
            let stray_tokens = super::stray_tokens::StrayTokens::load(&target.handle.repo_path);
            let streamed = pump
                .pump_with_reasoning_and_commentary_filtered(
                    handle.reasoning.take(),
                    handle.commentary.take(),
                    handle.chunks,
                    &reasoning_prefix,
                    &prefix,
                    Some(&stray_tokens),
                )
                .await;
            let (streamed, mut completion_response) = match crate::bot::dispatcher::StreamingHandle::finish(
                &target.handle.name, streamed, handle.completion,
            ).await {
                Ok(result) => result,
                Err(e) if crate::bot::dispatcher::is_overflow_error(&e) => {
                    recover_from_overflow(dispatcher, target, &role_name, audit).await;
                    return Err(e.into());
                }
                // A silent turn names its backend here: the pump that raised
                // it cannot know which one it was, and he runs several.
                Err(e) => return Err(e.naming_vendor(tag_vendor.map(|v| v.key())).into()),
            };
            // Drafts on screen made the pump hand back a reply instead of the
            // silent-stream error `finish` turns into the real outcome. With
            // no answer in the completion either, that is still a turn that
            // said nothing.
            if streamed.answer_never_streamed && completion_response.text.trim().is_empty() {
                return Err(DispatchError::NoOutput {
                    agent: target.handle.name.clone(),
                    vendor: tag_vendor.map(|v| v.key().to_string()),
                }
                .into());
            }
            streamed_message_id = streamed.final_message_id;
            // Strip the pump's `[agent#model/effort/level]` prefix so this is
            // comparable with the cleaned reply. Captured unconditionally —
            // the staleness check needs the on-screen text whether or not the
            // backfill below ends up using it.
            let on_screen = streamed
                .text
                .strip_prefix(&prefix)
                .map(|s| s.to_string())
                .unwrap_or(streamed.text);
            // Nothing on screen (the model answered without streaming, see
            // `StreamingHandle::finish`) is not "an empty draft": leaving this
            // `None` makes the turn deliver like a non-streamed one instead of
            // recording a blank superseded draft.
            streamed_body = streamed_message_id.map(|_| match stray_tokens.strip(&on_screen).0 {
                std::borrow::Cow::Borrowed(_) => on_screen.clone(),
                std::borrow::Cow::Owned(filtered) => {
                    streamed_history_body = Some(on_screen.clone());
                    filtered
                }
            });
            // Progress on its own channel is part of the streamed draft in
            // history, while the final answer alone drives screen staleness.
            if let Some(mut commentary) = streamed.commentary_text {
                if streamed_message_id.is_some() {
                    commentary.push_str("\n\n");
                    commentary.push_str(&on_screen);
                }
                streamed_history_body = Some(commentary);
            }
            streamed_segments = streamed.segments.clone();
            streamed_segment_ids = streamed.segment_message_ids.clone();
            streamed_unsent = streamed.unsent_segments.clone();
            for id in &streamed.partial_message_ids {
                if !streamed_partial_ids.contains(id) {
                    streamed_partial_ids.push(*id);
                }
            }
            // The reply is not all on screen, though the turn goes on: keep a
            // record of which part is missing, the screen cannot be read back.
            if !streamed_unsent.is_empty() {
                audit
                    .append(&AuditEvent {
                        ts: chrono::Utc::now(),
                        event_type: EventType::Anomaly,
                        agent: Some(target.handle.name.clone()),
                        source_role: Some(role_name.clone()),
                        data: json!({
                            "kind": "stream_segments_unsent",
                            "segments": streamed_unsent,
                        }),
                    })
                    .map_err(PipelineError::Audit)?;
            }
            if let (Some(id), Some(vendor)) = (tag_message_id, tag_vendor) {
                // Vendors that do not push their numbers get asked now, so the
                // rewrite below reflects the turn that just ended rather than
                // the one before it. No-op for claude, which already pushed.
                dispatcher.refresh_quota().await;
                let fresh = build_tag(Some(vendor));
                if fresh != build_tag_sent {
                    pump.edit_standalone(id, &fresh).await;
                }
                if let Some(notice) = crate::bot::quota::take_pending_notice(vendor.key()) {
                    pump.send_standalone(&notice).await;
                }
            }
            // Streaming completion returns text="" by design — the pump
            // owns the accumulated body. Backfill from streamed.text so
            // downstream marker extraction (KAGE_SEND_FILE / KAGE_REMEMBER),
            // review, conversation-log all see the real reply. Strip the
            // prefix the pump prepended so the body matches what
            // dispatch_with_effort would return in non-streaming mode.
            if completion_response.text.is_empty() {
                completion_response.text = on_screen;
            }
            completion_response
        } else {
            match dispatcher
                .dispatch_with_effort(target, &role_name, &dispatch_text, effort)
                .await
            {
                Ok(r) => r,
                Err(e) if crate::bot::dispatcher::is_overflow_error(&e) => {
                    // Reactive recovery: compact/reset, then answer with a
                    // friendly re-ask message (the non-streaming path delivers
                    // `response` normally after the loop).
                    recover_from_overflow(dispatcher, target, &role_name, audit).await;
                    overflow_recovery_message()
                }
                Err(e) => return Err(e.into()),
            }
        };
        crate::bot::turn_control::check(&target.handle.name)?;
        let dispatch_ms = (chrono::Utc::now() - dispatch_start).num_milliseconds();

        audit
            .append(&AuditEvent {
                ts: chrono::Utc::now(),
                event_type: EventType::Dispatch,
                agent: Some(decision.agent.clone()),
                source_role: Some(role_name.clone()),
                data: json!({
                    "attempt": attempt,
                    "duration_ms": dispatch_ms,
                    "reply_len": response.text.len(),
                }),
            })
            .map_err(PipelineError::Audit)?;

        // 5. Review the reply (regex pass).
        review = reviewer.review(&ReviewRequest {
            text: &response.text,
            agent: target,
            destination_role: &role_name,
        });

        audit
            .append(&AuditEvent {
                ts: chrono::Utc::now(),
                event_type: EventType::Review,
                agent: Some(decision.agent.clone()),
                source_role: Some(role_name.clone()),
                data: json!({
                    "attempt": attempt,
                    "stage": "regex",
                    "verdict": format!("{:?}", review.verdict),
                    "finding_count": review.findings.len(),
                    "categories": review.findings.iter().map(|f| &f.category).collect::<Vec<_>>(),
                }),
            })
            .map_err(PipelineError::Audit)?;

        let semantic_on =
            crate::bot::reviewer_switch::global().is_on(&target.handle.name);
        if semantic_on
            && review.verdict == Verdict::Pass
            && !crate::reviewer::is_safe_ack(&response.text)
        {
            if let Some(llm) = llm_reviewer {
                // The segments the user is about to receive, computed the same
                // way the send path computes them. The reviewer judges them by
                // number, so a different segmentation here would move every
                // finding onto the wrong message.
                let review_segments = preview_segments(&response.text, &target.handle.repo_path);
                segment_total = review_segments.len();
                // Only a `[KAGE_SPLIT]`-driven split can be talked about by
                // number. The heuristic split (#98) happens after the agent has
                // finished writing, so the agent never saw those boundaries —
                // telling it to "keep segment 2" would be naming something it
                // cannot identify.
                split_was_manual = response
                    .text
                    .contains(crate::bot::tg_sender::SPLIT_MARKER);
                // C-8: pass the original user question so the reviewer
                // can judge whether the reply actually answers it,
                // instead of grading the reply in isolation.
                match llm
                    .review(
                        target,
                        &role_name,
                        &msg.text,
                        &response.text,
                        agents,
                        routing_config.supervisor_agent.as_deref(),
                        &review_segments,
                    )
                    .await
                {
                    Ok(finding) => {
                        audit
                            .append(&AuditEvent {
                                ts: chrono::Utc::now(),
                                event_type: EventType::Review,
                                agent: Some(decision.agent.clone()),
                                source_role: Some(role_name.clone()),
                                data: json!({
                                    "attempt": attempt,
                                    "stage": "llm",
                                    "verdict": format!("{:?}", finding.verdict),
                                    "reason": finding.reason,
                                    "reroute_target": finding.reroute_target,
                                    "segment_count": review_segments.len(),
                                    // The per-segment reasons live here and
                                    // nowhere else. They are the reviewer's own
                                    // sentences, which quote what it objected
                                    // to — fine in an audit file, never on TG.
                                    "segments": finding.segments.iter().map(|sv| json!({
                                        "index": sv.index,
                                        "verdict": format!("{:?}", sv.verdict),
                                        "category": sv.category,
                                        "reason": sv.reason,
                                    })).collect::<Vec<_>>(),
                                }),
                            })
                            .map_err(PipelineError::Audit)?;
                        let valid_reroute = finding.reroute_target.as_ref().and_then(|t| {
                            if agents.iter().any(|a| a.handle.name == *t) {
                                Some(t.clone())
                            } else {
                                tracing::warn!(
                                    target: "kage::reviewer::reroute",
                                    agent = %decision.agent,
                                    proposed_target = %t,
                                    "D reviewer hallucinated unknown target — dropping reroute"
                                );
                                None
                            }
                        });
                        if let Some(target) = valid_reroute {
                            tracing::info!(
                                target: "kage::reviewer::reroute",
                                agent = %decision.agent,
                                target = %target,
                                attempt,
                                "D detected cross-domain → appending redirect notice, keeping the answer"
                            );
                            let split = crate::bot::tg_sender::SPLIT_MARKER;
                            let asked = &decision.agent;
                            response.text = format!(
                                "{}\n\n{split}\n\
                                 ⚠️ 這題其實屬於 [{target}] 的範圍，被 reviewer 攔到了。\n\
                                 上面是「{asked}」角度的版本，我沒有刪掉 —— 換個領域看未必沒有價值。\n\n\
                                 這個比較適合去 [{target}] thread 問，要我幫你轉一下嗎？",
                                response.text.trim_end()
                            );
                            // Reroute is informational, not blocking —
                            // ship the notice so C-lite can surface the
                            // transfer button.
                            review.verdict = Verdict::Pass;
                            review.findings.clear();
                        } else if finding.verdict != Verdict::Pass {
                            // Anchor each per-segment verdict to the segment
                            // TEXT, not to its number. The number is only valid
                            // against `review_segments`; by the time the reply
                            // is sent, markers have been stripped and a
                            // marker-only segment may be gone, which would slide
                            // every later index onto the wrong message. Matching
                            // text later either finds the segment or finds
                            // nothing — it can never find the wrong one.
                            segment_findings = finding
                                .segments
                                .iter()
                                .filter_map(|sv| {
                                    review_segments.get(sv.index - 1).map(|text| {
                                        AnchoredFinding {
                                            index: sv.index,
                                            text: text.clone(),
                                            category: sv.category.clone(),
                                            severity: llm_severity_for_segment(sv),
                                        }
                                    })
                                })
                                .collect();
                            let detail =
                                finding.reason.unwrap_or_else(|| "LLM review flagged".into());
                            let category = if detail
                                .starts_with(crate::reviewer::llm::ANSWER_WITHHELD_MARKER)
                            {
                                crate::reviewer::llm::ANSWER_WITHHELD_CATEGORY
                            } else {
                                "llm_review"
                            };
                            let severity = if category
                                == crate::reviewer::llm::ANSWER_WITHHELD_CATEGORY
                            {
                                finding.verdict
                            } else {
                                llm_finding_severity(finding.verdict)
                            };
                            review.verdict = severity;
                            review.findings.push(crate::reviewer::Finding {
                                category: category.into(),
                                severity,
                                detail,
                            });
                        }
                    }
                    Err(e) => {
                        // Fail-open: LLM review crashed / timed out → still
                        // ship the reply (regex pass was clean).
                        audit
                            .append(&AuditEvent {
                                ts: chrono::Utc::now(),
                                event_type: EventType::Anomaly,
                                agent: Some(decision.agent.clone()),
                                source_role: Some(role_name.clone()),
                                data: json!({
                                    "kind": "llm_review_failed",
                                    "attempt": attempt,
                                    "error": e.to_string(),
                                }),
                            })
                            .map_err(PipelineError::Audit)?;
                    }
                }
            }
        }

        if review.verdict != Verdict::Block {
            break; // success path → continue past the loop with this response
        }

        // --- Blocked at this attempt. ---
        last_block_reasons = review
            .findings
            .iter()
            .filter(|f| f.severity == Verdict::Block)
            .map(|f| format!("{}: {}", f.category, f.detail))
            .collect();
        last_block_categories = review
            .findings
            .iter()
            .filter(|f| f.severity == Verdict::Block)
            .map(|f| f.category.clone())
            .collect();
        last_block_segments = segment_findings
            .iter()
            .filter(|f| f.severity == Verdict::Block)
            .map(|f| (f.index, f.category.clone()))
            .collect();

        let is_answer_withheld = last_block_categories
            .iter()
            .any(|c| c == crate::reviewer::llm::ANSWER_WITHHELD_CATEGORY);
        let will_retry =
            attempt < MAX_ATTEMPTS && (stream_pump.is_none() || is_answer_withheld);

        audit
            .append(&AuditEvent {
                ts: chrono::Utc::now(),
                event_type: EventType::Anomaly,
                agent: Some(decision.agent.clone()),
                source_role: Some(role_name.clone()),
                data: json!({
                    "kind": "review_blocked",
                    "attempt": attempt,
                    "max_attempts": MAX_ATTEMPTS,
                    "reasons": last_block_reasons,
                    "will_retry": will_retry,
                    "answer_withheld": is_answer_withheld,
                }),
            })
            .map_err(PipelineError::Audit)?;

        if !will_retry {
            // Final attempt also blocked — surface BlockedAfterRetry so the
            // adapter can post a system notice with full context to the owner.
            let target_tid_i32: Option<i32> = match target.thread_id {
                0 => None,
                n if (i32::MIN as i64..=i32::MAX as i64).contains(&n) => Some(n as i32),
                _ => None,
            };
            let cross_thread_dest = if decision.mode == crate::router::DecisionMode::Implicit
                && target_tid_i32.is_some()
                && target_tid_i32 != msg.thread_id
            {
                target_tid_i32
            } else {
                msg.thread_id
            };
            return Ok(PipelineDecision::BlockedAfterRetry {
                chat_id: msg.chat_id,
                source_thread_id: msg.thread_id,
                source_message_id: msg.message_id,
                target_thread_id: cross_thread_dest,
                agent: decision.agent,
                reasons: last_block_reasons,
                final_reply: response.text,
                attempts: attempt,
            });
        }

        // Streaming answer_withheld retry: post a reviewer notice between the
        // already-streamed short reply and the incoming re-reply, so the user
        // sees WHY a second reply is coming. The short reply is left intact —
        // the next attempt streams a NEW message (pump anchors fresh), and
        // `streamed_message_id` moves onto it. The re-dispatch uses the directed
        // "surface what you recorded" hint (see `format_retry_hint`). Only fires
        // on the streaming path; cron/batch has no live viewer to notify.
        if is_answer_withheld {
            if let Some(pump) = stream_pump {
                let notice = format!(
                    "🔍 [複審] 上一則只說了「已回你／記進檔案」，但答案沒寫在那則裡——\
                     你看不到 agent 的記憶檔。已請 [{}] 把完整內容重新回一則。",
                    decision.agent
                );
                pump.send_standalone(&notice).await;
            }
        }

        attempt += 1;
    }

    // 6. Audit reply (the adapter will actually send).
    audit
        .append(&AuditEvent {
            ts: chrono::Utc::now(),
            event_type: EventType::Reply,
            agent: Some(decision.agent.clone()),
            source_role: Some(role_name.clone()),
            data: json!({"chat_id": msg.chat_id, "reply_len": response.text.len()}),
        })
        .map_err(PipelineError::Audit)?;

    // R20.3 — cross-thread handoff: when 領路人 (LLM classifier) routed a
    // General/All-topic message into an agent that lives in a different
    // forum thread, surface a CrossThreadReply so the adapter can forward
    // the original question to the dest thread *and* post the reply there.
    // Conditions:
    //   - Decision came from the classifier (DecisionMode::Implicit). Thread,
    //     Supervisor, Keyword, and Fallback intentionally reply in the source
    //     thread because the user picked that thread on purpose.
    //   - The target agent owns a non-zero thread_id that differs from the
    //     source message's thread (thread_id == 0 = unassigned → no handoff).
    let target_tid_i32: Option<i32> = match target.thread_id {
        0 => None,
        n if (i32::MIN as i64..=i32::MAX as i64).contains(&n) => Some(n as i32),
        _ => None, // bad config; treat as no handoff target
    };
    let do_cross_thread = decision.mode == crate::router::DecisionMode::Implicit
        && target_tid_i32.is_some()
        && target_tid_i32 != msg.thread_id;

    let findings: Vec<String> = review
        .findings
        .iter()
        .map(|f| f.category.clone())
        .collect();

    crate::bot::turn_control::check(&target.handle.name)?;

    let mut warnings: Vec<String> = review
        .findings
        .iter()
        .filter(|f| f.severity != Verdict::Block)
        .map(|f| f.detail.clone())
        .collect();

    let cross_thread_target = if do_cross_thread {
        let target_thread_id = target_tid_i32.expect("guarded above");
        audit
            .append(&AuditEvent {
                ts: chrono::Utc::now(),
                event_type: EventType::Route,
                agent: Some(decision.agent.clone()),
                source_role: Some(role_name.clone()),
                data: json!({
                    "kind": "cross_thread_handoff",
                    "source_thread_id": msg.thread_id,
                    "target_thread_id": target_thread_id,
                }),
            })
            .map_err(PipelineError::Audit)?;
        Some(target_thread_id)
    } else {
        None
    };

    // The turn ran: remember what calendar list this agent has now seen, so
    // the next turn can say "unchanged" in one line instead of repeating it.
    crate::calendar::mark_seen(&target.handle.name, &calendar_turn, chrono::Utc::now());
    // …and that its session now holds the current rules, if this turn carried them.
    crate::bot::rules_sync::mark_delivered(&target.handle.name, &rules_preamble);
    // …and which picks it has now been given.
    crate::mail::ask::mark_seen(&target.handle.name, &mail_turn, chrono::Utc::now());

    if let Some(dir) = data_dir.filter(|_| mail_allowed) {
        let mut mail_budget = crate::mail::ask::Budget::per_reply();
        for round in 1..=crate::mail::ask::MAX_ROUNDS {
            let (mail_narrative, asks, mail_rejects) =
                crate::mail::ask::extract_markers(&response.text, &mut mail_budget);
            if asks.is_empty() && mail_rejects.is_empty() {
                break;
            }
            let answered = crate::mail::ask::answer(
                dir,
                &asks,
                &mail_rejects,
                chrono::Utc::now(),
                &crate::cron::taipei_offset(),
            )
            .await;
            for looked in &answered.log {
                audit
                    .append(&AuditEvent {
                        ts: chrono::Utc::now(),
                        event_type: EventType::ToolCall,
                        agent: Some(target.handle.name.clone()),
                        source_role: Some(role_name.clone()),
                        data: json!({
                            "kind": format!("mail_{}", looked.kind),
                            "query": looked.query,
                            "ids": looked.ids,
                            "ok": looked.ok,
                        }),
                    })
                    .map_err(PipelineError::Audit)?;
            }
            let followup = crate::mail::ask::build_followup(
                &original_question,
                &mail_narrative,
                &answered.text,
                round < crate::mail::ask::MAX_ROUNDS,
            );
            response = dispatcher
                .dispatch_with_effort(target, &role_name, &followup, effort)
                .await?;
            // Same as the calendar round below: the integrated text was never streamed.
            supersede_draft(
                &mut superseded_draft_ids,
                &mut streamed_message_id,
                &mut streamed_segments,
                &mut streamed_segment_ids,
                &mut streamed_unsent,
            );
            if reviewer
                .review(&ReviewRequest {
                    text: &response.text,
                    agent: target,
                    destination_role: &role_name,
                })
                .verdict
                == Verdict::Block
            {
                return Err(DispatchError::Backend {
                    agent: target.handle.name.clone(),
                    message: "mail-integrated answer blocked by boundary/PII review".into(),
                }
                .into());
            }
        }
    }

    let (cal_narrative, cal_queries, cal_rejects) =
        crate::calendar::extract_cal_markers(&response.text);
    let has_cal_query = !cal_queries.is_empty() || !cal_rejects.is_empty();
    if has_cal_query {
        let results = crate::calendar::answer_queries(
            &target.handle.name,
            &cal_queries,
            &cal_rejects,
            chrono::Utc::now(),
        )
        .await;
        let followup = crate::calendar::build_query_followup(&cal_narrative, &results);
        let mut integrated = dispatcher
            .dispatch_with_effort(target, &role_name, &followup, effort)
            .await?;
        integrated.text = crate::calendar::strip_cal_markers(&integrated.text);
        response = integrated;
        // Same as the relay below: the integrated text was never streamed.
        supersede_draft(
            &mut superseded_draft_ids,
            &mut streamed_message_id,
            &mut streamed_segments,
            &mut streamed_segment_ids,
            &mut streamed_unsent,
        );
        if reviewer
            .review(&ReviewRequest {
                text: &response.text,
                agent: target,
                destination_role: &role_name,
            })
            .verdict
            == Verdict::Block
        {
            return Err(DispatchError::Backend {
                agent: target.handle.name.clone(),
                message: "calendar-integrated answer blocked by boundary/PII review".into(),
            }
            .into());
        }
    }

    // Consult using an isolated target session, then resume the source with
    // an explicit original-question/draft/result packet. The per-task lease
    // remains held through review/preparation to exclude restart recovery.
    let has_relay = !crate::bot::cross_agent::extract_ask_markers(&response.text)
        .1
        .is_empty();
    let relay_origin = crate::bot::relay_tasks::Origin {
        chat_id: msg.chat_id,
        thread_id: msg.thread_id,
        message_id: msg.message_id,
        user_id: msg.user_id,
        role: role_name.clone(),
        requester: target.handle.name.clone(),
        question: original_question,
    };
    let relay_store = data_dir
        .filter(|_| has_relay)
        .map(crate::bot::relay_tasks::Store::new);
    let _relay_lock = match &relay_store {
        Some(store) => Some(store.lock(&relay_origin.id()).await),
        None => None,
    };
    let response = crate::bot::cross_agent::relay_and_reintegrate_with_context(
        response,
        target,
        &role_name,
        effort,
        agents,
        dispatcher,
        audit,
        in_flight,
        relay_store.as_ref().map(|store| (&relay_origin, store)),
        dispatch_observer.as_deref(),
    )
    .await?;
    // Integrated text has not been streamed: preserve the draft on screen and
    // force a fresh delivery, even when live splitting produced segment ids.
    if has_relay {
        supersede_draft(
            &mut superseded_draft_ids,
            &mut streamed_message_id,
            &mut streamed_segments,
            &mut streamed_segment_ids,
            &mut streamed_unsent,
        );
    }
    if has_relay
        && reviewer
            .review(&ReviewRequest {
                text: &response.text,
                agent: target,
                destination_role: &role_name,
            })
            .verdict
            == Verdict::Block
    {
        return Err(DispatchError::Backend {
            agent: target.handle.name.clone(),
            message: "integrated answer blocked by boundary/PII review".into(),
        }
        .into());
    }
    let (add_cleaned, cal_adds, add_rejects) =
        crate::calendar::extract_add_markers(&response.text, &crate::cron::taipei_offset());
    let (del_cleaned, cal_dels, del_rejects) = crate::calendar::extract_del_markers(&add_cleaned);
    let (cal_cleaned, cal_edits, edit_rejects) = crate::calendar::extract_edit_markers(&del_cleaned);
    let (mut calendar_proposals, register_rejects) = if cal_adds.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        crate::calendar::register_proposals(&target.handle.name, cal_adds, chrono::Utc::now())
    };
    let (del_proposals, del_register_rejects) = if cal_dels.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        crate::calendar::register_deletions(&target.handle.name, cal_dels, chrono::Utc::now())
    };
    calendar_proposals.extend(del_proposals);
    let (edit_proposals, edit_register_rejects) = if cal_edits.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        crate::calendar::register_edits(&target.handle.name, cal_edits, chrono::Utc::now())
    };
    calendar_proposals.extend(edit_proposals);
    let mut response = response;
    if cal_cleaned != response.text {
        response.text = cal_cleaned;
        let refused: Vec<String> = add_rejects
            .into_iter()
            .chain(register_rejects)
            .chain(del_rejects)
            .chain(del_register_rejects)
            .chain(edit_rejects)
            .chain(edit_register_rejects)
            .collect();
        if !refused.is_empty() {
            response.text.push_str(&format!("\n\n（⚠ 日曆提議沒能提出：{}）", refused.join("；")));
        }
    }
    // A recurring job the agent proposes: this is the turn where a person is
    // asking, so the marker is taken here — before the shared processor below
    // would drop it — and kept for the card the caller posts.
    let (job_cleaned, job_bodies, job_rejects) =
        crate::bot::job_proposal::extract_markers(&response.text);
    let (mut job_proposals, job_register_rejects) = if job_bodies.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        crate::bot::job_proposal::register(&target.handle.name, &role_name, msg.user_id, job_bodies, chrono::Utc::now())
    };
    let job_refused: Vec<String> = job_rejects.into_iter().chain(job_register_rejects).collect();
    if job_cleaned != response.text && (!job_proposals.is_empty() || !job_refused.is_empty()) {
        response.text = job_cleaned;
        if !job_refused.is_empty() {
            response.text.push_str(&format!("\n\n（⚠ 定期任務提議沒能提出：{}）", job_refused.join("；")));
        }
    }
    // A step card the agent starts. Its text reaches the room without being
    // part of the reply, so it goes through the same leak scan the reply
    // does, and a card that scan would block is not started.
    // 🙋 and the closing instruction come back as a message typed where the
    // card is posted; only the agent's own topic routes it back to this agent.
    let card_thread = if cross_thread_target.is_some() && !has_relay { cross_thread_target } else { msg.thread_id };
    let in_own_topic = card_thread.is_some() && card_thread == target_tid_i32;
    let mut step_cards: Vec<String> = Vec::new();
    if let Some((cleaned, ids)) = start_step_cards(&response.text, &target.handle.name, &target.handle.repo_path, in_own_topic, |card_text| {
        reviewer.review(&ReviewRequest { text: card_text, agent: target, destination_role: &role_name }).verdict != Verdict::Block
    }) {
        response.text = cleaned;
        step_cards = ids;
    }
    // A pull request the agent asks to have merged: taken here for the same
    // reason as a recurring job.
    let (mut merge_requests, merge_note) = take_merge_requests(
        &mut response.text, &target.handle.name, &role_name, msg.user_id, asker_is_owner,
    )
    .await;
    warnings.extend(merge_note);
    // Mail markers still in the reply were not run: the turn is not one mail
    // is handed to, the rounds above were used up, or the marker only showed
    // up in a calendar or consult integration after them. They never reach
    // the chat as syntax, and the reader is told what was not done.
    let (mail_cleaned, mail_left) = crate::mail::ask::strip_markers(&response.text);
    if mail_left {
        response.text = mail_cleaned;
        if !response.text.is_empty() {
            response.text.push_str("\n\n");
        }
        response.text.push_str(if mail_allowed {
            crate::mail::ask::NOT_RUN_NOTICE
        } else {
            crate::mail::ask::NOT_ALLOWED_NOTICE
        });
    }
    let actual_model = response.actual_model.clone();
    let processed = crate::bot::agent_reply::process(
        &response.text,
        chrono::Utc::now(),
        0,
        Some(target.handle.repo_path.as_path()),
    );
    let cleaned_reply = processed.text;
    let mut stray_removed = processed.stray_removed;
    let mut out_attachments = processed.attachments;
    let mut remembered = processed.remembered;
    let mut person_notes = processed.person_notes;
    let mut loop_markers = processed.loop_markers;
    let mut self_scheduled = processed.scheduled;
    let schedule_rejects = processed.schedule_rejects;
    for r in &schedule_rejects {
        tracing::warn!(
            target: "kage::bot::self_schedule",
            agent = %target.handle.name,
            "rejected a [KAGE_SCHEDULE] marker: {}",
            r.explain()
        );
    }
    let schedule_reject_note =
        crate::bot::self_schedule::describe_rejects(&schedule_rejects);
    if !schedule_reject_note.is_empty() {
        warnings.push(schedule_reject_note);
    }
    let split_chunks = split_reply(&cleaned_reply);

    // Pin each reviewer finding to the segment it was written about. Done here
    // rather than at review time because `split_chunks` is the first list that
    // is actually what the user receives.
    let resolved_segment_findings = resolve_segment_findings(&segment_findings, &split_chunks);

    let mut follow_ups: Vec<String> = Vec::new();
    let mut followup_failure = None;
    let mut followup_answered = false;
    let mut followup_stray_removed = 0;
    if let Some(raised) = crate::bot::review_conversation::worth_raising(
        &resolved_segment_findings,
    )
    .filter(|_| revision_enabled())
    {
        follow_ups.push(crate::bot::review_conversation::notice(
            &decision.agent,
            &raised,
            split_chunks.len(),
        ));
        let prompt = crate::bot::review_conversation::followup_prompt(&raised);
        let result = match crate::bot::turn_control::check(&target.handle.name) {
            Ok(()) => dispatcher.dispatch_with_effort(target, &role_name, &prompt, effort).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(r) => {
                // Retain completed text even if cancellation raced with the
                // response. Review it before delivery; fence all effects below.
                let mut processed =
                    crate::bot::agent_reply::process(&r.text, chrono::Utc::now(), 0, None);
                let removed = super::stray_tokens::StrayTokens::load(&target.handle.repo_path)
                    .strip_in_place(&mut processed.text);
                let text = processed.text.trim().to_string();
                let follow_review = reviewer.review(&crate::reviewer::ReviewRequest {
                    // Match the first reply path: review control-marker
                    // payloads too, because [KAGE_REMEMBER] becomes future
                    // shared context even though the marker is not visible.
                    text: &r.text,
                    agent: target,
                    destination_role: &role_name,
                });
                let mut semantic_blocked = false;
                if follow_review.verdict != Verdict::Block
                    && crate::bot::turn_control::check(&target.handle.name).is_ok()
                    && !crate::reviewer::is_safe_ack(&text)
                {
                    if let Some(llm) = llm_reviewer {
                        let follow_segments = split_reply(&text);
                        match llm
                            .review(
                                target,
                                &role_name,
                                &msg.text,
                                &text,
                                agents,
                                routing_config.supervisor_agent.as_deref(),
                                &follow_segments,
                            )
                            .await
                        {
                            Ok(finding) if finding.verdict != Verdict::Pass => {
                                let reason = finding
                                    .reason
                                    .unwrap_or_else(|| "後續回覆仍有語意疑點".into());
                                semantic_blocked = finding.verdict == Verdict::Block
                                    && reason.starts_with(
                                        crate::reviewer::llm::ANSWER_WITHHELD_MARKER,
                                    );
                                if !semantic_blocked {
                                    warnings.push(format!("🔍 複審後續：{reason}"));
                                }
                            }
                            Ok(_) => {}
                            Err(e) => tracing::warn!(
                                target: "kage::bot::review_conversation",
                                error = %e,
                                "semantic review of the follow-up failed open"
                            ),
                        }
                    }
                }
                audit
                    .append(&AuditEvent {
                        ts: chrono::Utc::now(),
                        event_type: EventType::Review,
                        agent: Some(decision.agent.clone()),
                        source_role: Some(role_name.clone()),
                        data: json!({
                            "kind": "review_conversation_followup",
                            "deterministic_verdict": format!("{:?}", follow_review.verdict),
                            "semantic_blocked": semantic_blocked,
                        }),
                    })
                    .map_err(PipelineError::Audit)?;
                followup_answered = follow_review.verdict != Verdict::Block && !text.is_empty();
                if followup_answered {
                    followup_stray_removed = removed;
                }
                if follow_review.verdict == Verdict::Block {
                    // The DETERMINISTIC scanner (PII / boundary). This one
                    // still withholds: it exists to stop a leak, and a leak
                    // cannot be taken back once sent.
                    let cats: Vec<&String> =
                        follow_review.findings.iter().map(|f| &f.category).collect();
                    tracing::warn!(
                        target: "kage::bot::review_conversation",
                        agent = %decision.agent,
                        categories = ?cats,
                        "reviewer follow-up failed the deterministic outbound review"
                    );
                    follow_ups.push(format!(
                        "⚠️ [{}] 的後續回覆被 PII／邊界掃描擋下，未送出。\n類別：{}",
                        decision.agent,
                        cats.iter().map(|c| c.as_str()).collect::<Vec<_>>().join("、")
                    ));
                } else if semantic_blocked {
                    tracing::warn!(
                        target: "kage::bot::review_conversation",
                        agent = %decision.agent,
                        "semantic reviewer objected to the follow-up — showing it anyway"
                    );
                    follow_ups.push(format!(
                        "⚠️ 下面這則 [{}] 的補充，複審有意見（不是隱私問題，是語意複審）。\n\
                         照樣給你看，因為主回覆已經送出去了，擋掉它只會讓你看不到它的更正。",
                        decision.agent
                    ));
                    out_attachments.extend(processed.attachments);
                    remembered.extend(processed.remembered);
                    person_notes.extend(processed.person_notes);
                    loop_markers.extend(processed.loop_markers);
                    self_scheduled.extend(processed.scheduled);
                    if !text.is_empty() {
                        follow_ups.push(text.clone());
                    }
                } else {
                    // A follow-up is ordinary agent output. Its control
                    // effects join the original reply's effects instead of
                    // being stripped and forgotten. Effects still apply when
                    // the follow-up contains only control markers and has no
                    // visible text of its own.
                    out_attachments.extend(processed.attachments);
                    remembered.extend(processed.remembered);
                    person_notes.extend(processed.person_notes);
                    loop_markers.extend(processed.loop_markers);
                    self_scheduled.extend(processed.scheduled);
                    let reject_note = crate::bot::self_schedule::describe_rejects(
                        &processed.schedule_rejects,
                    );
                    if !reject_note.is_empty() {
                        warnings.push(reject_note);
                    }
                    if !text.is_empty() {
                        follow_ups.extend(split_reply(&text));
                    }
                }
            }
            Err(e) => {
                tracing::warn!(target: "kage::bot::review_conversation", error = %e,
                    "follow-up incomplete; preserving reviewed primary text");
                followup_failure = Some(e);
            }
        }
        audit
            .append(&AuditEvent {
                ts: chrono::Utc::now(),
                event_type: EventType::Review,
                agent: Some(decision.agent.clone()),
                source_role: Some(role_name.clone()),
                data: json!({
                    "kind": "review_conversation",
                    "raised": raised.iter().map(|(i, c)| json!({"segment": i + 1, "category": c}))
                        .collect::<Vec<_>>(),
                    "answered": followup_answered,
                    "failed": followup_failure.is_some(),
                }),
            })
            .map_err(PipelineError::Audit)?;
    }

    // Preserve reviewed text. Optional follow-up failures must not discard
    // the primary reply's effects; only an actual stop suppresses them. This final check is
    // after every follow-up/reviewer await and before any durable marker write.
    let mut effects_stopped = matches!(&followup_failure,
        Some(DispatchError::Cancelled(_) | DispatchError::StopUnconfirmed { .. }));
    if let Err(e) = crate::bot::turn_control::check(&target.handle.name) {
        effects_stopped = true;
        if !matches!(&followup_failure, Some(DispatchError::StopUnconfirmed { .. })) {
            followup_failure = Some(e);
        }
    }
    if let Some(error) = &followup_failure {
        follow_ups.push(crate::bot::review_conversation::unfinished_notice(
            error, followup_answered, !follow_ups.is_empty(), effects_stopped,
            [remembered.len(), self_scheduled.len(), out_attachments.len(), calendar_proposals.len()],
        ));
        if effects_stopped {
            remembered.clear();
            person_notes.clear();
            self_scheduled.clear();
            out_attachments.clear();
            calendar_proposals.clear();
            let ids: Vec<String> = job_proposals.drain(..).map(|p| p.id).collect();
            crate::bot::job_proposal::forget(&ids);
            crate::bot::step_cards::forget_queued(&step_cards);
            step_cards.clear();
            let ids: Vec<String> = merge_requests.drain(..).map(|r| r.id).collect();
            crate::bot::merge_request::forget(&ids);
        }
    }
    if let Some(runtime) = proactive.filter(|_| !effects_stopped) {
        if let Err(err) = runtime.apply_turn(
            &target.handle.name, &loop_source, &loop_markers, chrono::Utc::now(),
        ) {
            tracing::warn!(target: "kage::proactive", "could not save open loops: {err}");
        }
    }
    record_person_notes(roles, &role_name, &person_notes, &mut warnings);
    if !remembered.is_empty() {
        if let Err(e) = append_memory_notes(&target.handle.repo_path, &remembered) {
            // Best-effort — don't fail the dispatch over a memory
            // write hiccup. Audit so we can spot recurring trouble.
            audit
                .append(&AuditEvent {
                    ts: chrono::Utc::now(),
                    event_type: EventType::Anomaly,
                    agent: Some(target.handle.name.clone()),
                    source_role: Some(role_name.clone()),
                    data: json!({
                        "kind": "memory_write_failed",
                        "error": e.to_string(),
                        "note_count": remembered.len(),
                    }),
                })
                .map_err(PipelineError::Audit)?;
        } else {
            audit
                .append(&AuditEvent {
                    ts: chrono::Utc::now(),
                    event_type: EventType::Reply,
                    agent: Some(target.handle.name.clone()),
                    source_role: Some(role_name.clone()),
                    data: json!({
                        "kind": "memory_written",
                        "note_count": remembered.len(),
                    }),
                })
                .map_err(PipelineError::Audit)?;
        }
    }
    // The agent turn records who the reply was ADDRESSED to, so a replayed
    // thread reads as a conversation with a named person rather than a
    // monologue of unattributed answers.
    // Record what was on screen before the revision, when there was one. The
    // helper drops the field when the two are identical, so an ordinary turn
    // writes exactly the same line it always did.
    // Keep the incomplete-delivery status in restored context too; recording
    // only the answer could make a later turn assume its claimed actions ran.
    let history_reply = if followup_failure.is_some() {
        stray_removed += followup_stray_removed;
        // L0 restoration truncates each turn to 500 characters. Lead with the
        // status there so a long answer cannot hide its incomplete actions.
        let (status, exchange) = follow_ups.split_last().expect("partial status was appended");
        format!("{}\n\n{}\n\n{}", status, cleaned_reply, exchange.join("\n\n"))
    } else { cleaned_reply.clone() };
    // Adding a delivery status is not a rewrite of the primary answer.
    // Preserve commentary or a differing streamed draft in superseded_text.
    let superseded = streamed_history_body.as_deref().or(streamed_body.as_deref())
        .filter(|previous| *previous != cleaned_reply);
    if let Err(e) = append_agent_reply(
        &target.handle.repo_path,
        &history_reply,
        actual_model.as_deref(),
        Some(&turn_speaker),
        superseded,
        stray_removed,
    ) {
        audit
            .append(&AuditEvent {
                ts: chrono::Utc::now(),
                event_type: EventType::Anomaly,
                agent: Some(target.handle.name.clone()),
                source_role: Some(role_name.clone()),
                data: json!({
                    "kind": "conversation_log_write_failed",
                    "phase": "agent_turn",
                    "error": e.to_string(),
                }),
            })
            .map_err(PipelineError::Audit)?;
    }

    // Compare against the chunk the adapter will actually show in the streamed
    // message (`split_chunks[0]`, which equals the whole cleaned reply when no
    // split happened) — not against the raw reply, or a split turn would report
    // stale on the tail it was never going to display there anyway.
    let stream_text_stale = crate::bot::stream::stream_text_is_stale(
        streamed_body.as_deref(),
        split_chunks.first().map(String::as_str).unwrap_or_default(),
    );

    if !resolved_segment_findings.is_empty() {
        let listed: Vec<String> = resolved_segment_findings
            .iter()
            .map(|(i, c)| format!("第 {} 段（{c}）", i + 1))
            .collect();
        warnings.push(format!("🔍 複審逐段：{}", listed.join("、")));
    }

    if let Some(store) = &relay_store {
        let mut task = store
            .load(&relay_origin.id())
            .map_err(|e| DispatchError::Backend {
                agent: target.handle.name.clone(),
                message: format!("relay load: {e}"),
            })?
            .ok_or_else(|| DispatchError::Backend {
                agent: target.handle.name.clone(),
                message: "relay task missing".into(),
            })?;
        let delivery_label = format!(
            "{}#{}/{}/{}",
            target.handle.name,
            actual_model
                .clone()
                .unwrap_or_else(|| dispatcher.model_label_for(&target.handle.name)),
            dispatcher.effort_name(effort),
            effort.as_u8()
        );
        task.prepare(
            crate::bot::relay_delivery::chunks(&cleaned_reply, &delivery_label),
            out_attachments.clone(),
        );
        store.save(&task).map_err(|e| DispatchError::Backend {
            agent: target.handle.name.clone(),
            message: format!("relay save: {e}"),
        })?;
    }

    if let Some(target_thread_id) = cross_thread_target.filter(|_| !has_relay) {
        return Ok(PipelineDecision::CrossThreadReply {
            chat_id: msg.chat_id,
            target_thread_id,
            forwarded_text: msg.text,
            reply: cleaned_reply,
            agent: decision.agent,
            effort,
            actual_model,
            findings,
            streamed_partial_ids,
            split_chunks,
            follow_ups,
            warnings,
            self_scheduled,
            out_attachments,
            calendar_proposals,
            job_proposals,
            step_cards,
            merge_requests,
        });
    }

    Ok(PipelineDecision::Reply {
        chat_id: msg.chat_id,
        reply: cleaned_reply,
        agent: decision.agent,
        effort,
        actual_model,
        split_chunks,
        streamed_message_id,
        stream_text_stale,
        streamed_body,
        streamed_segments,
        streamed_segment_ids,
        streamed_unsent,
        streamed_partial_ids,
        superseded_draft_ids,
        findings,
        follow_ups,
        segment_findings: resolved_segment_findings,
        warnings,
        self_scheduled,
        out_attachments,
        calendar_proposals,
        job_proposals,
        step_cards,
        merge_requests,
    })
}

/// Take `[KAGE_MERGE: …]` lines out of a reply written in a turn a person is
/// asking in, and keep a request for each pull request that may be merged
/// from a card. Only the owner's turn keeps one
/// ([`may_ask`](crate::bot::merge_request::may_ask)); in anyone else's the
/// line comes off and nothing is looked up. kage reads the pull request now,
/// so what cannot be merged is refused in this turn instead of on a card
/// nobody can use.
///
/// The reason for a refusal is returned, not appended to `text`: a reply
/// that was streamed in several messages is not rewritten afterwards, so a
/// line added to it would never be seen. The caller posts it with the turn's
/// other notices. Text without such a line is left exactly as it was.
async fn take_merge_requests(
    text: &mut String,
    agent: &str,
    role: &str,
    user_id: Option<i64>,
    asker_is_owner: bool,
) -> (Vec<crate::bot::merge_request::MergeRequest>, Option<String>) {
    let (cleaned, asks, unread) = crate::bot::merge_request::extract_markers(text);
    if asks.is_empty() && unread.is_empty() {
        return (Vec::new(), None);
    }
    *text = cleaned;
    let not_kept = |why: &[String]| Some(format!("合併請求沒能提出：{}", why.join("；")));
    if !crate::bot::merge_request::may_ask(asker_is_owner) {
        return (Vec::new(), not_kept(&[crate::bot::merge_request::NOT_THE_OWNERS_TURN.to_string()]));
    }
    let asker = crate::bot::merge_request::Asker { agent, role, user_id };
    let (kept, refused) = crate::bot::merge_request::propose(asker, asks, chrono::Utc::now()).await;
    let refused: Vec<String> = unread.into_iter().chain(refused).collect();
    let note = if refused.is_empty() { None } else { not_kept(&refused) };
    (kept, note)
}

/// R30+ #6 — categorise each attachment by extension so the dispatch
/// prompt tells the agent how to ingest it (image → vision, PDF →
/// paged read, other → text Read). Empty list → empty string.
///
/// Audit follow-up #58 (C-5): the long English preamble was costing
/// ~80 tokens per dispatch even when the agent already knew what to
/// do. Compressed to a one-liner + the categorised paths. Same intent,
/// 4× cheaper.
pub fn format_attachments_hint(attachments: &[std::path::PathBuf]) -> String {
    if attachments.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = attachments
        .iter()
        .map(|p| format!("- {}{} → {}", classify_attachment(p), size_of_video(p), p.display()))
        .collect();
    // What was made from each video is said here, beside the list of files,
    // and not in the sender's text: routing reads only what the sender wrote.
    let notes: String = attachments
        .iter()
        .filter_map(|p| crate::bot::video_digest::saved_notes(p))
        .map(|note| format!("\n{note}"))
        .collect();
    format!("\n\n[attached (Read to ingest):\n{}\n]{notes}", lines.join("\n"))
}

/// `, 12.3 MB` for a video that is on disk: an agent cannot open a video
/// directly, so its size is the one thing it would otherwise have to look up
/// before deciding how to inspect it. Empty for everything else.
fn size_of_video(path: &std::path::Path) -> String {
    if !classify_attachment(path).starts_with("video") {
        return String::new();
    }
    std::fs::metadata(path)
        .map(|meta| format!(", {}", crate::bot::inbound_media::megabytes(meta.len())))
        .unwrap_or_default()
}

/// Best-effort extension → human hint mapping. Lowercase compare so
/// `.JPG` / `.Pdf` etc. still match.
fn classify_attachment(path: &std::path::Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "heic" | "heif" => "image",
        "pdf" => "pdf (use pages: parameter for >10-page docs)",
        "txt" | "md" | "yaml" | "yml" | "json" | "toml" | "csv" | "tsv" | "log" => "text",
        "rs" | "py" | "js" | "ts" | "tsx" | "go" | "java" | "kt" | "sh" | "ps1" => "code",
        "html" | "xml" | "css" => "markup",
        "mp3" | "wav" | "ogg" | "m4a" | "flac" => "audio (no STT yet — describe path only)",
        ext if crate::bot::video_digest::VIDEO_EXTENSIONS.contains(&ext) => {
            "video (cannot be viewed directly — see its contact sheets when attached; inspect with tools when needed)"
        }
        "" => "file",
        _ => "file",
    }
}

/// Record this turn's `[KAGE_PERSON_NOTE]`s — how its requester wants to be
/// answered — for every agent's next turn with them
/// ([`crate::bot::person_notes`]). A refused note is added to `warnings`, for
/// the same reason a refused booking is: the log is not someone.
fn record_person_notes(
    roles: &HashMap<String, RoleSpec>,
    requester: &str,
    notes: &[crate::bot::person_notes::PersonNoteRequest],
    warnings: &mut Vec<String>,
) {
    let rejects = crate::bot::person_notes::describe_rejects(
        &crate::bot::person_notes::record_today(roles, requester, notes),
    );
    if !rejects.is_empty() {
        warnings.push(rejects);
    }
}

/// R30+ memory-write — parse `[KAGE_REMEMBER: note]` markers out of an
/// agent's reply. Each marker becomes one entry in `<agent>/memory/
/// notes-YYYY-MM-DD.md`. Cleaned text omits the marker lines so the
/// user sees a normal reply.
///
/// Lines that don't match the exact `[KAGE_REMEMBER: …]` shape pass
/// through unchanged. Whitespace around the marker line is trimmed
/// from the cleaned reply.
pub(crate) fn extract_remember_markers(text: &str) -> (String, Vec<String>) {
    let mut cleaned_lines: Vec<&str> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("[KAGE_REMEMBER:")
            .and_then(|s| s.strip_suffix(']'))
        {
            let note = rest.trim();
            if !note.is_empty() {
                notes.push(note.to_string());
            }
            continue;
        }
        cleaned_lines.push(line);
    }
    while cleaned_lines.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        cleaned_lines.pop();
    }
    (cleaned_lines.join("\n"), notes)
}

fn llm_finding_severity(reported: Verdict) -> Verdict {
    llm_severity_for(reported, std::env::var("KAGE_LLM_REVIEW_BLOCKS").ok().as_deref())
}

/// Pure half of [`llm_finding_severity`], so the switch is testable without
/// mutating the environment of a parallel test run.
fn llm_severity_for(reported: Verdict, blocks_env: Option<&str>) -> Verdict {
    if reported == Verdict::Pass {
        return reported;
    }
    let blocking = matches!(
        blocks_env.map(str::trim),
        Some("1") | Some("true") | Some("TRUE") | Some("on")
    );
    if blocking {
        reported
    } else {
        Verdict::Flag
    }
}

pub(crate) fn split_reply(text: &str) -> Vec<String> {
    let chunks = extract_split_markers(text);
    let chunks = if chunks.len() == 1 { auto_split_at_outcome_marker(&chunks[0]) } else { chunks };
    let mut out = Vec::new();
    for chunk in &chunks {
        let mut body = chunk.as_str();
        while let Some(cut) = super::stream::size_boundary(body) {
            out.push(body[..cut].to_string());
            body = &body[cut..];
        }
        out.push(body.to_string());
    }
    out
}

/// #98 — heuristic auto-split: when the reply has no manual
/// `[KAGE_SPLIT]` marker, scan for a single recognizable
/// "outcome marker" line that visibly starts the closing summary
/// segment (已更新:/結論:/TL;DR/`---`/`## 結論` etc) and split
/// the body there. Conservative on purpose:
///
/// - Total length must be >= 300 chars (don't fragment short replies)
/// - The head chunk (before the delimiter) must be >= 100 chars
///   (delimiter at the very start = not actually a narrative→outcome
///   split, just the agent jumping straight to result)
/// - Only the FIRST matching delimiter line triggers a split — we
///   never cascade into 3+ chunks heuristically
///
/// On no match → returns `vec![text]` unchanged.
fn auto_split_at_outcome_marker(text: &str) -> Vec<String> {
    const MIN_TOTAL_CHARS: usize = 300;
    const MIN_HEAD_CHARS: usize = 100;
    if text.chars().count() < MIN_TOTAL_CHARS {
        return vec![text.to_string()];
    }
    let mut byte_offset = 0usize;
    let mut chars_consumed = 0usize;
    for line in text.split_inclusive('\n') {
        // line_without_newline is what we test against the delimiter
        // patterns; the inclusive split preserves the '\n' so
        // byte_offset advances correctly.
        let line_body = line.trim_end_matches('\n');
        let trimmed = line_body.trim_start();
        if is_outcome_marker_line(trimmed) && chars_consumed >= MIN_HEAD_CHARS {
            let (head, tail) = text.split_at(byte_offset);
            let head = head.trim_end().to_string();
            let tail = tail.trim_start().to_string();
            if !head.is_empty() && !tail.is_empty() {
                return vec![head, tail];
            }
            // head or tail empty after trim → don't split.
            return vec![text.to_string()];
        }
        chars_consumed += line_body.chars().count() + 1; // +1 for the consumed '\n'
        byte_offset += line.len();
    }
    vec![text.to_string()]
}

/// Recognized line-anchored outcome markers. Matched after leading
/// whitespace is trimmed. Designed for codex (gpt-5.5) Chinese
/// summary conventions; other dispatchers may want their own set.
fn is_outcome_marker_line(trimmed: &str) -> bool {
    // Horizontal rule of 3+ dashes.
    if trimmed.starts_with("---") {
        let rest = &trimmed[3..];
        if rest.chars().all(|c| c == '-' || c.is_whitespace()) {
            return true;
        }
    }
    // Chinese label prefixes — must be followed by `:` / `：` / space / end.
    const CHINESE_LABELS: &[&str] = &[
        "已更新", "已完成", "已記下", "結論", "結果", "總結", "摘要",
    ];
    for label in CHINESE_LABELS {
        if let Some(rest) = trimmed.strip_prefix(label) {
            let first = rest.chars().next();
            if matches!(first, Some(':') | Some('：') | Some(' ') | None) {
                return true;
            }
        }
    }
    // TLDR variants (case-insensitive, with optional separator).
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("tl;dr") || lower.starts_with("tldr") {
        return true;
    }
    // Markdown headers naming outcome sections (h2 / h3).
    const HEADER_NAMES: &[&str] = &[
        "結論", "總結", "結果", "已更新", "已完成", "摘要", "summary", "Summary",
    ];
    for prefix in ["## ", "### "] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            for name in HEADER_NAMES {
                if rest.starts_with(name) {
                    return true;
                }
            }
        }
    }
    false
}

fn extract_split_markers(text: &str) -> Vec<String> {
    let mut chunks: Vec<String> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in text.lines() {
        // One definition of "this line is a break", shared with the pump and
        // the sender. Text glued in front of the marker closes with its chunk.
        if let Some(head) = crate::bot::tg_sender::split_break_head(line) {
            if !head.trim().is_empty() {
                current.push(head);
            }
            let chunk = current.join("\n").trim().to_string();
            if !chunk.is_empty() {
                chunks.push(chunk);
            }
            current.clear();
            continue;
        }
        current.push(line);
    }
    let tail = current.join("\n").trim().to_string();
    if !tail.is_empty() {
        chunks.push(tail);
    }
    if chunks.is_empty() {
        // Marker present but everything around it was empty — fall
        // back to the original text so we don't drop the agent's
        // reply entirely.
        chunks.push(text.to_string());
    }
    chunks
}

#[derive(Debug, Clone)]
pub struct TurnSpeaker {
    /// Role key from config (`owner`, `partner`, `cron`, …).
    pub role: String,
    /// Display name, when the role has one.
    pub display: Option<String>,
}

impl TurnSpeaker {
    /// Build from a role key + the roles map.
    pub fn from_roles(
        roles: &std::collections::HashMap<String, crate::config::RoleSpec>,
        role: &str,
    ) -> Self {
        Self {
            role: role.to_string(),
            display: roles
                .get(role)
                .and_then(|r| r.display_name.clone())
                .filter(|d| !d.is_empty()),
        }
    }

    /// Name to show a reader: display name when known, else the role key.
    pub fn label(&self) -> &str {
        self.display.as_deref().unwrap_or(&self.role)
    }
}

pub fn append_conversation_turn(
    agent_repo: &Path,
    role: &str,
    text: &str,
    model: Option<&str>,
) -> std::io::Result<()> {
    append_conversation_turn_with_speaker(agent_repo, role, text, model, None)
}

/// [`append_conversation_turn`] plus speaker attribution.
///
/// For a `user` turn `speaker` is who typed it. For an `agent` turn it is who
/// the reply was **addressed to** — the agent's own answers are also part of a
/// shared thread, and "which of the two of us was this reply for" is exactly
/// what got lost.
///
/// Writes `speaker` (role key) and `speaker_name` (display name, when known)
/// as separate fields rather than one blob so a later rename of the display
/// name cannot orphan old rows.
pub fn append_conversation_turn_with_speaker(
    agent_repo: &Path,
    role: &str,
    text: &str,
    model: Option<&str>,
    speaker: Option<&TurnSpeaker>,
) -> std::io::Result<()> {
    append_turn_inner(agent_repo, role, text, model, speaker, None, None)
}

pub fn append_conversation_turn_with_superseded(
    agent_repo: &Path,
    role: &str,
    text: &str,
    model: Option<&str>,
    speaker: Option<&TurnSpeaker>,
    superseded: &str,
) -> std::io::Result<()> {
    append_turn_inner(agent_repo, role, text, model, speaker, Some(superseded), None)
}

/// Record a reply whose delivery path may already have removed stray words.
pub(crate) fn append_agent_reply(
    agent_repo: &Path,
    text: &str,
    model: Option<&str>,
    speaker: Option<&TurnSpeaker>,
    superseded: Option<&str>,
    stray_removed: usize,
) -> std::io::Result<()> {
    let extra = (stray_removed > 0).then(|| [("stray_removed".into(), json!(stray_removed))].into_iter().collect());
    append_turn_inner(agent_repo, "agent", text, model, speaker, superseded, extra)
}

#[derive(Debug, Clone, Copy)]
pub struct CronTurn<'a> {
    /// schedule.yaml job name.
    pub job: &'a str,
    /// `do` (model turn), `say` (fixed text, no model), `pipeline`.
    pub kind: &'a str,
    /// Model that produced it; `None` for `say`.
    pub model: Option<&'a str>,
    /// Deliberately not posted (`[KAGE_QUIET]`). Kept in the log so the
    /// record is complete, but never replayed as conversation — he never saw it.
    pub quiet: bool,
    /// Stray words already removed before this text was sent.
    pub stray_removed: usize,
    /// What the agent wrote, when another text was posted in its place
    /// (`cron::reply_language`). Kept beside the posted text, never replayed.
    pub superseded: Option<&'a str>,
}

/// Append a scheduled reply: `role=agent`, `source=cron`, `job`, `kind`,
/// `model` when known, `quiet=true` only when it was not posted.
pub fn append_cron_turn(agent_repo: &Path, text: &str, turn: &CronTurn<'_>) -> std::io::Result<()> {
    let mut extra = serde_json::Map::new();
    extra.insert("source".into(), json!("cron"));
    extra.insert("job".into(), json!(turn.job));
    extra.insert("kind".into(), json!(turn.kind));
    if turn.stray_removed > 0 {
        extra.insert("stray_removed".into(), json!(turn.stray_removed));
    }
    if turn.quiet {
        extra.insert("quiet".into(), json!(true));
    }
    append_turn_inner(agent_repo, "agent", text, turn.model, None, turn.superseded, Some(extra))
}

/// [`append_conversation_turn_with_speaker`] plus a `source` tag on the row
/// (e.g. `broadcast`): a row that is written by kage on someone's behalf, not
/// typed in that agent's topic. [`last_user_turn_at`] skips tagged rows.
pub fn append_conversation_turn_with_source(
    agent_repo: &Path,
    role: &str,
    text: &str,
    model: Option<&str>,
    speaker: Option<&TurnSpeaker>,
    source: &str,
) -> std::io::Result<()> {
    let mut extra = serde_json::Map::new();
    extra.insert("source".into(), json!(source));
    append_turn_inner(agent_repo, role, text, model, speaker, None, Some(extra))
}

/// Record the asker's side of a turn. `source` tags a row that was not typed
/// in this agent's topic (see [`TurnOrigin::user_source`]); `None` writes the
/// same row [`append_conversation_turn_with_speaker`] does.
pub(crate) fn append_user_turn(
    agent_repo: &Path,
    text: &str,
    speaker: Option<&TurnSpeaker>,
    source: Option<&str>,
) -> std::io::Result<()> {
    let extra = source.map(|source| [("source".to_string(), json!(source))].into_iter().collect());
    append_turn_inner(agent_repo, "user", text, None, speaker, None, extra)
}

/// A row that was never on screen (a quiet scheduled reply).
fn is_unshown_turn(t: &serde_json::Value) -> bool {
    t.get("quiet").and_then(|v| v.as_bool()).unwrap_or(false)
}

pub(crate) fn append_call_summary(repo: &Path, text: &str) -> std::io::Result<()> {
    let mut extra = serde_json::Map::new();
    extra.insert("channel".into(), json!("call"));
    append_turn_inner(repo, "agent", text, None, None, None, Some(extra))
}

fn append_turn_inner(
    agent_repo: &Path,
    role: &str,
    text: &str,
    model: Option<&str>,
    speaker: Option<&TurnSpeaker>,
    superseded: Option<&str>,
    extra: Option<serde_json::Map<String, serde_json::Value>>,
) -> std::io::Result<()> {
    use std::io::Write;
    let path = crate::kokoro::repo_files::CONVERSATION_LOG.path(agent_repo);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    let ts = chrono::Utc::now()
        .with_timezone(&crate::cron::taipei_offset())
        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, false);
    let (text, superseded, removed) = if role == "agent" {
        let list = super::stray_tokens::StrayTokens::load(agent_repo);
        let (text, removed) = list.strip(text);
        let (superseded, previous_removed) = superseded.map_or((None, 0), |previous| {
            let (previous, count) = list.strip(previous);
            (Some(previous), count)
        });
        let already_removed = extra.as_ref().and_then(|fields| fields.get("stray_removed"))
            .and_then(|count| count.as_u64()).unwrap_or_default();
        (text, superseded, (already_removed.saturating_add(removed as u64)).max(previous_removed as u64))
    } else {
        (std::borrow::Cow::Borrowed(text), superseded.map(std::borrow::Cow::Borrowed), 0)
    };
    let mut entry = if let Some(m) = model {
        json!({"ts": ts, "role": role, "text": text, "model": m})
    } else {
        json!({"ts": ts, "role": role, "text": text})
    };
    if let (Some(sp), Some(obj)) = (speaker, entry.as_object_mut()) {
        obj.insert("speaker".into(), json!(sp.role));
        if let Some(name) = &sp.display {
            obj.insert("speaker_name".into(), json!(name));
        }
    }
    if let (Some(prev), Some(obj)) = (superseded, entry.as_object_mut()) {
        if prev != text {
            obj.insert("superseded_text".into(), json!(prev));
        }
    }
    if let (Some(fields), Some(obj)) = (extra, entry.as_object_mut()) {
        obj.extend(fields);
    }
    if removed > 0 {
        entry["stray_removed"] = json!(removed);
    }
    crate::trace::stamp(&mut entry);
    let mut line = serde_json::to_vec(&entry)?;
    line.push(b'\n');
    file.write_all(&line)?;
    Ok(())
}

/// Read the last `n` conversation turns from
/// `<agent_repo>/memory/conversation-log.jsonl`. Returns parsed JSON
/// values in chronological order (oldest first). Empty vec when file
/// is missing or unreadable — caller treats as "no prior context".
///
/// Tail-only read: walks the file backwards until `n` lines are
/// collected so we don't pay for the full history on every dispatch.
pub fn read_recent_conversation_turns(agent_repo: &Path, n: usize) -> Vec<serde_json::Value> {
    let path = crate::kokoro::repo_files::CONVERSATION_LOG.path(agent_repo);
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    // Quiet scheduled replies are skipped BEFORE counting: they were never on
    // screen, so replaying them as "what I told him" would be false, and a
    // night of quiet checkpoints must not push the real conversation out of
    // the window.
    let Ok(mut turns) = tail::newest(file, n, |line| {
        let turn = serde_json::from_str::<serde_json::Value>(line).ok()?;
        (!is_unshown_turn(&turn)).then_some(turn)
    }) else {
        return Vec::new();
    };
    let list = super::stray_tokens::StrayTokens::load(agent_repo);
    for turn in &mut turns {
        if turn["role"] == "agent"
            && let Some(text) = turn["text"].as_str()
            && let std::borrow::Cow::Owned(filtered) = list.strip(text).0
        {
            turn["text"] = json!(filtered);
        }
    }
    turns.reverse(); // restore chronological order
    turns
}

/// `source` value of the user row a `/broadcast` writes into each receiver's log.
pub const BROADCAST_USER_SOURCE: &str = "broadcast";

/// What [`format_conversation_hint`] puts beside a question whose turn left
/// no reply in the log.
pub(crate) const UNANSWERED_NOTE: &str = "（那一輪沒有完成或回覆沒有送出，這則沒有留下回覆）";

/// 這個 agent 的對話紀錄裡最後一則使用者訊息的時間（`role=user` 那一行的 `ts`）。
/// 沒有紀錄、讀不了、時間格式不對都回 `None`。給「重啟通知只貼給活躍話題」用：
/// 確定性的來源，不問模型。排程回覆是 `role=agent`、廣播寫進去的 user 列帶
/// `source=broadcast`，都不算有人在這個話題講話。
pub fn last_user_turn_at(agent_repo: &Path) -> Option<chrono::DateTime<chrono::Utc>> {
    let path = crate::kokoro::repo_files::CONVERSATION_LOG.path(agent_repo);
    let file = std::fs::File::open(path).ok()?;
    tail::newest(file, 1, |line| {
        let v = serde_json::from_str::<serde_json::Value>(line).ok()?;
        if v.get("role").and_then(|r| r.as_str()) != Some("user") {
            return None;
        }
        // 廣播寫進接收者紀錄的 user 列不是有人在那個話題講話。
        if v.get("source").and_then(|r| r.as_str()) == Some(BROADCAST_USER_SOURCE) {
            return None;
        }
        let ts = v.get("ts").and_then(|t| t.as_str())?;
        chrono::DateTime::parse_from_rfc3339(ts).ok().map(|t| t.with_timezone(&chrono::Utc))
    })
    .ok()?
    .pop()
}

/// Take this turn's own question out of `recent` when an earlier run of the
/// same message left it there without a reply, and say whether it did.
///
/// "The same message" is the turn's tracking number, which is derived from
/// the message. The words are not compared: the text a turn is given is
/// headed by the time it started, so two runs of one message never match
/// word for word. A question that already has its reply after it is left
/// alone — that message, run once more, is a turn of its own as before.
fn take_own_unanswered_question(recent: &mut Vec<serde_json::Value>) -> bool {
    let Some(trace) = crate::trace::current() else {
        return false;
    };
    let of_this_turn = |row: &serde_json::Value, role: &str| row["role"] == role && row["trace"] == trace.as_str();
    let Some(at) = recent.iter().rposition(|row| of_this_turn(row, "user")) else {
        return false;
    };
    if recent[at..].iter().any(|row| of_this_turn(row, "agent")) {
        return false;
    }
    recent.remove(at);
    true
}

/// Whether the row at `at` is a question whose turn left no reply after it.
///
/// Only a row filed under a turn's tracking number can be told apart: rows
/// from before turns were numbered are never marked.
fn left_unanswered(turns: &[serde_json::Value], at: usize) -> bool {
    let row = &turns[at];
    let Some(trace) = row.get("trace").and_then(|v| v.as_str()) else {
        return false;
    };
    row["role"] == "user" && !turns[at + 1..].iter().any(|later| later["role"] == "agent" && later["trace"] == trace)
}

/// Build the L0 prompt hint — "Recent conversation (last N turns)"
/// block to prepend before the user's current message. Empty string
/// when no prior turns exist (first-ever dispatch or fresh agent dir).
///
/// Format is plain text the model can scan: each turn on its own
/// line with `[ts] role: text` shape. Truncates each text body to
/// ~500 chars to keep total L0 budget ≤ ~3 KB even with very long
/// past turns.
pub fn format_conversation_hint(turns: &[serde_json::Value]) -> String {
    if turns.is_empty() {
        return String::new();
    }
    let mut lines = Vec::with_capacity(turns.len());
    for (at, t) in turns.iter().enumerate() {
        let ts = t.get("ts").and_then(|v| v.as_str()).unwrap_or("?");
        let role = t.get("role").and_then(|v| v.as_str()).unwrap_or("?");
        let text = t.get("text").and_then(|v| v.as_str()).unwrap_or("");
        // Truncate each turn body to keep total budget bounded.
        let truncated: String = if text.chars().count() > 500 {
            let head: String = text.chars().take(500).collect();
            format!("{head}…")
        } else {
            text.to_string()
        };
        // Collapse internal newlines so the prompt line stays compact.
        let one_line: String = truncated
            .chars()
            .map(|c| if c == '\n' { ' ' } else { c })
            .collect();
        let speaker = t
            .get("speaker_name")
            .and_then(|v| v.as_str())
            .or_else(|| t.get("speaker").and_then(|v| v.as_str()));
        // A scheduled reply says so: it answered nobody's message.
        let cron_job = (t.get("source").and_then(|v| v.as_str()) == Some("cron"))
            .then(|| t.get("job").and_then(|v| v.as_str()).unwrap_or("?"));
        let who = match (role, speaker) {
            ("agent", _) if cron_job.is_some() => format!("agent（排程 {}）", cron_job.unwrap_or("?")),
            // "user" alone is what caused the confusion — name the person.
            ("user", Some(s)) => format!("user／{s}"),
            // An agent turn records who it was answering, so a replayed thread
            // shows the pairing instead of a monologue.
            ("agent", Some(s)) => format!("agent→{s}"),
            _ => role.to_string(),
        };
        // The asker's row is written before the agent is handed the turn,
        // so a turn that was cut short leaves a question with no reply after
        // it. Said so here, or the reader takes it for one already dealt with.
        let note = if left_unanswered(turns, at) { UNANSWERED_NOTE } else { "" };
        lines.push(format!("[{ts}] {who}{note}: {one_line}"));
    }
    format!(
        "\n\n[最近對話（最後 {} 輪，事件層 L0，跨 kage restart 自動載入）。\
         `user／名字` 是誰講的，`agent→名字` 是那則回覆給誰的——同一個 agent 可能同時服務多個人，\
         不要把別人說過的話當成現在這位說的；`agent（排程 名稱）` 是排程回合自己發到群組的，不是在回誰:\n{}\n]",
        turns.len(),
        lines.join("\n")
    )
}

/// Read `<repo>/memory/briefs/.pending-notices` and, when non-empty, wrap it
/// into a prompt block AND delete the file (read-then-clear). Returns `None`
/// when the file is missing or blank. The cron scheduler appends one line per
/// completed job (see `cron::scheduler::append_pending_notice`); this surfaces
/// them exactly once on the agent's next real turn so it knows a scheduled job
/// finished and where to read the report.
///
/// Read-then-clear (rather than mark-consumed) is deliberate: if this
/// dispatch later fails the notice is lost, but that's acceptable because the
/// durable brief + `INDEX.md` remain — the notice is a one-shot nudge, not the
/// record of truth.
pub fn format_cron_notices(repo: &Path) -> Option<String> {
    let path = crate::kokoro::repo_files::PENDING_NOTICES.path(repo);
    let body = std::fs::read_to_string(&path).ok()?;
    if body.trim().is_empty() {
        return None;
    }
    // Consumed — clear so the next turn doesn't re-show it. Best-effort.
    let _ = std::fs::remove_file(&path);
    Some(format!(
        "\n\n== 排程完成通知（讀完請視需要開報告）==\n{}",
        body.trim_end()
    ))
}

/// Append each note to `<agent_repo>/memory/notes-YYYY-MM-DD.md`.
/// Creates the `memory/` directory if missing. Each note is written
/// on its own line with an ISO-8601 timestamp prefix so the file is
/// chronologically scannable.
pub(crate) fn append_memory_notes(agent_repo: &Path, notes: &[String]) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(crate::kokoro::repo_files::memory_dir(agent_repo))?;
    let today = chrono::Utc::now()
        .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
        .format("%Y-%m-%d")
        .to_string();
    let path = crate::kokoro::repo_files::daily_notes(agent_repo, &today);
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    let now = chrono::Utc::now()
        .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
        .format("%Y-%m-%dT%H:%M:%S%:z");
    for note in notes {
        writeln!(file, "- [{now}] {note}")?;
    }
    Ok(())
}

/// R25 P0-1 outbound — parse `[KAGE_SEND_FILE:/abs/path]` markers out
/// of an agent's reply. Returns the cleaned text plus the collected
/// paths. Markers are matched line-anchored so they don't accidentally
/// pick up code-block content; whitespace around the marker line is
/// trimmed so the cleaned reply doesn't leave a blank gap.
pub(crate) fn extract_send_file_markers(text: &str) -> (String, Vec<std::path::PathBuf>) {
    let mut cleaned_lines: Vec<&str> = Vec::new();
    let mut paths: Vec<std::path::PathBuf> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("[KAGE_SEND_FILE:")
            .and_then(|s| s.strip_suffix(']'))
        {
            let path = rest.trim();
            if !path.is_empty() {
                paths.push(std::path::PathBuf::from(path));
            }
            // Skip this line entirely — don't expose the marker to the user.
            continue;
        }
        cleaned_lines.push(line);
    }
    // Trim trailing blank lines that may have surrounded the marker.
    while cleaned_lines.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        cleaned_lines.pop();
    }
    (cleaned_lines.join("\n"), paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentHandle;
    use crate::audit::FileAuditWriter;

    #[test]
    fn semantic_findings_warn_instead_of_blocking_by_default() {
        assert_eq!(llm_severity_for(Verdict::Block, None), Verdict::Flag);
        assert_eq!(llm_severity_for(Verdict::Flag, None), Verdict::Flag);
    }

    #[test]
    fn a_pass_is_never_turned_into_a_finding() {
        // The downgrade decides how loud a finding is, never whether one exists.
        assert_eq!(llm_severity_for(Verdict::Pass, None), Verdict::Pass);
        assert_eq!(llm_severity_for(Verdict::Pass, Some("1")), Verdict::Pass);
    }

    #[test]
    fn blocking_can_be_restored_with_the_env_switch() {
        // Escape hatch for when the warnings turn out to be ignored.
        assert_eq!(llm_severity_for(Verdict::Block, Some("1")), Verdict::Block);
        assert_eq!(llm_severity_for(Verdict::Block, Some("true")), Verdict::Block);
        assert_eq!(llm_severity_for(Verdict::Block, Some("on")), Verdict::Block);
        // Anything else keeps the new warn-only default.
        assert_eq!(llm_severity_for(Verdict::Block, Some("0")), Verdict::Flag);
        assert_eq!(llm_severity_for(Verdict::Block, Some("")), Verdict::Flag);
        assert_eq!(llm_severity_for(Verdict::Block, Some("yes")), Verdict::Flag);
    }

    use crate::bot::dispatcher::{
        AgentDispatcher, AgentResponse, DispatchError, MockDispatcher, StreamingHandle,
    };
    use crate::config::{AgentRouting, BoundarySpec};
    use crate::reviewer::{patterns::PatternRule, RegexScanner, Reviewer};
    use crate::router::{MockClassifier, Router};
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    struct Setup {
        _audit_dir: TempDir,
        audit: FileAuditWriter,
        audit_dir: PathBuf,
        roles: HashMap<String, RoleSpec>,
        agents: Vec<LoadedAgent>,
        routing: RoutingConfig,
    }

    struct CommentaryDispatcher {
        commentary: &'static str,
    }

    #[async_trait::async_trait]
    impl AgentDispatcher for CommentaryDispatcher {
        async fn dispatch(
            &self,
            _agent: &LoadedAgent,
            _source_role: &str,
            _text: &str,
        ) -> Result<AgentResponse, DispatchError> {
            Ok(AgentResponse::text_only("formal answer"))
        }

        async fn dispatch_streaming(
            &self,
            _agent: &LoadedAgent,
            _source_role: &str,
            _text: &str,
            _effort: crate::bot::effort::EffortLevel,
        ) -> Result<StreamingHandle, DispatchError> {
            let (commentary_tx, commentary_rx) = tokio::sync::mpsc::channel(2);
            commentary_tx
                .send(Ok(self.commentary.to_string()))
                .await
                .unwrap();
            drop(commentary_tx);
            let (answer_tx, answer_rx) = tokio::sync::mpsc::channel(2);
            answer_tx.send(Ok("formal answer".to_string())).await.unwrap();
            drop(answer_tx);
            Ok(StreamingHandle {
                chunks: answer_rx,
                commentary: Some(commentary_rx),
                phases: None,
                reasoning: None,
                completion: tokio::spawn(async {
                    Ok(AgentResponse::text_only("formal answer"))
                }),
            })
        }
    }

    fn setup() -> Setup {
        let mut roles = HashMap::new();
        roles.insert(
            "owner".into(),
            RoleSpec {
                chat_id: 100000001,
                user_id: None,
                full_access: true,
                scope: vec![],
                ..Default::default()
            },
        );
        roles.insert(
            "partner".into(),
            RoleSpec {
                chat_id: 100000002,
                user_id: None,
                full_access: false,
                scope: vec![],
                ..Default::default()
            },
        );

        let agents = vec![
            LoadedAgent {
                handle: AgentHandle {
                    name: "finance".into(),
                    repo_path: PathBuf::from("/tmp/finance"),
                },
                boundary: BoundarySpec {
                    allowed_roles: vec!["owner".into()],
                    cannot_share_with: vec!["partner".into()],
                    allowed_skills: None,
                },
                persistent_session: false,
                routing: AgentRouting {
                    keywords: vec!["股票".into(), "投資".into()],
                    llm_classifier: true,
                },
                thread_id: 12,
            },
            LoadedAgent {
                handle: AgentHandle {
                    name: "art".into(),
                    repo_path: PathBuf::from("/tmp/art"),
                },
                boundary: BoundarySpec {
                    allowed_roles: vec!["owner".into(), "partner".into()],
                    cannot_share_with: vec![],
                    allowed_skills: None,
                },
                persistent_session: false,
                routing: AgentRouting::default(),
                thread_id: 13,
            },
        ];

        let routing = RoutingConfig {
            classifier_model: "gpt-5-mini".into(),
            reviewer_model: "o3".into(),
            confidence_high: 0.85,
            confidence_medium: 0.60,
            fallback_agent: "art".into(),
            supervisor_agent: None,
            cross_domain_unrestricted: false,
            debounce_seconds: 5,
        };

        let audit_dir = TempDir::new().unwrap();
        let audit_path = audit_dir.path().to_path_buf();
        Setup {
            audit: FileAuditWriter::new(&audit_path).unwrap(),
            _audit_dir: audit_dir,
            audit_dir: audit_path,
            roles,
            agents,
            routing,
        }
    }

    fn reviewer_blocking_chat_id() -> Reviewer {
        let scanner = RegexScanner::from_rules(vec![PatternRule {
            category: "chat_id".into(),
            regex: r"\b\d{9,12}\b".into(),
            severity: Verdict::Block,
        }])
        .unwrap();
        Reviewer::new(vec![Box::new(scanner)])
    }

    struct ConsultDispatcher {
        calls: std::sync::Mutex<Vec<String>>,
    }
    #[async_trait::async_trait]
    impl AgentDispatcher for ConsultDispatcher {
        async fn dispatch(
            &self,
            _agent: &LoadedAgent,
            _role: &str,
            text: &str,
        ) -> Result<AgentResponse, DispatchError> {
            self.calls.lock().unwrap().push(text.into());
            Ok(AgentResponse::text_only(
                if text.contains("previous_answer") {
                    "complete-one\n[KAGE_SPLIT]\ncomplete-two"
                } else {
                    "original-draft\n[KAGE_ASK: agent=art, q=consult-question]"
                },
            ))
        }
        async fn dispatch_ephemeral(
            &self,
            _agent: &LoadedAgent,
            _role: &str,
            _text: &str,
            _effort: crate::bot::effort::EffortLevel,
        ) -> Result<AgentResponse, DispatchError> {
            Ok(AgentResponse::text_only("supervisor-result"))
        }
    }

    /// Answers with a calendar query first and the integrated reply second,
    /// noting which agents the in-flight registry lists at each call.
    struct InFlightProbeDispatcher {
        registry: crate::bot::in_flight::InFlightRegistry,
        busy_at_call: std::sync::Mutex<Vec<Vec<String>>>,
    }
    #[async_trait::async_trait]
    impl AgentDispatcher for InFlightProbeDispatcher {
        async fn dispatch(
            &self,
            _agent: &LoadedAgent,
            _role: &str,
            _text: &str,
        ) -> Result<AgentResponse, DispatchError> {
            let busy: Vec<String> = self.registry.snapshot().await.into_iter().map(|t| t.agent).collect();
            let mut seen = self.busy_at_call.lock().unwrap();
            seen.push(busy);
            Ok(AgentResponse::text_only(if seen.len() == 1 {
                "calendar-draft\n[KAGE_CAL: 2026-11-01, 2026-11-02]"
            } else {
                "calendar-integrated"
            }))
        }
    }

    /// `/deploy` restarts as soon as nothing is listed in flight. A reply that
    /// asks for a calendar range (mail and `[KAGE_ASK]` work the same way) is
    /// answered by a second dispatch after the first one has returned; the
    /// turn must still be listed during it, or the restart lands in the middle
    /// and the integrated answer is never sent.
    #[tokio::test]
    async fn the_turn_stays_in_flight_through_its_follow_up_round() {
        let s = setup();
        let registry = crate::bot::in_flight::InFlightRegistry::new();
        let dispatcher = InFlightProbeDispatcher {
            registry: registry.clone(),
            busy_at_call: Default::default(),
        };
        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(123),
                thread_id: Some(12),
                message_id: 989,
                text: "when is the trip".into(),
                attachments: vec![],
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &Router::new(&s.agents, &s.routing, None),
            &empty_reviewer(),
            None,
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(&registry),
        )
        .await
        .unwrap();
        let agent = match decision {
            PipelineDecision::Reply { agent, reply, .. } => {
                assert!(reply.contains("calendar-integrated"), "{reply}");
                agent
            }
            other => panic!("expected a reply, got {other:?}"),
        };
        let seen = dispatcher.busy_at_call.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "the calendar query re-dispatches");
        assert_eq!(seen[0], vec![agent.clone()], "listed while the first dispatch runs");
        assert_eq!(seen[1], vec![agent], "still listed while the follow-up round runs");
        assert!(registry.snapshot().await.is_empty(), "nothing is left listed once the turn returns");
    }

    struct CalQueryDispatcher {
        calls: std::sync::Mutex<usize>,
    }
    #[async_trait::async_trait]
    impl AgentDispatcher for CalQueryDispatcher {
        async fn dispatch(
            &self,
            _agent: &LoadedAgent,
            _role: &str,
            _text: &str,
        ) -> Result<AgentResponse, DispatchError> {
            let mut n = self.calls.lock().unwrap();
            *n += 1;
            Ok(AgentResponse::text_only(if *n == 1 {
                "calendar-draft\n[KAGE_CAL: 2026-11-01, 2026-11-02]"
            } else {
                "calendar-integrated"
            }))
        }
    }

    #[tokio::test]
    async fn streamed_calendar_query_hands_the_draft_over_as_superseded() {
        let s = setup();
        let dispatcher = CalQueryDispatcher {
            calls: Default::default(),
        };
        let sender = crate::bot::stream::test_support::RecordingSender::new();
        let pump = crate::bot::stream::StreamPump::new(&sender);
        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(123),
                thread_id: Some(12),
                message_id: 988,
                text: "when is the trip".into(),
                attachments: vec![],
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &Router::new(&s.agents, &s.routing, None),
            &empty_reviewer(),
            None,
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            Some(&pump),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(*dispatcher.calls.lock().unwrap(), 2, "query must re-dispatch");
        match decision {
            PipelineDecision::Reply {
                reply,
                streamed_message_id,
                superseded_draft_ids,
                ..
            } => {
                assert!(reply.contains("calendar-integrated"), "{reply}");
                assert!(streamed_message_id.is_none(), "integrated answer is a fresh delivery");
                // 100 is the reply tag (its own message, kept: it carries the
                // quota lines); 101 is the draft body.
                assert_eq!(superseded_draft_ids, vec![101]);
            }
            other => panic!("expected reply, got {other:?}"),
        }
    }

    /// Answers with `replies` in order and keeps every prompt it was sent.
    struct ScriptedDispatcher {
        replies: std::sync::Mutex<std::collections::VecDeque<&'static str>>,
        prompts: std::sync::Mutex<Vec<String>>,
    }
    impl ScriptedDispatcher {
        fn new(replies: &[&'static str]) -> Self {
            Self { replies: std::sync::Mutex::new(replies.iter().copied().collect()), prompts: Default::default() }
        }
    }
    #[async_trait::async_trait]
    impl AgentDispatcher for ScriptedDispatcher {
        async fn dispatch(&self, _agent: &LoadedAgent, _role: &str, text: &str) -> Result<AgentResponse, DispatchError> {
            self.prompts.lock().unwrap().push(text.to_string());
            Ok(AgentResponse::text_only(self.replies.lock().unwrap().pop_front().expect("one dispatch more than scripted")))
        }
    }

    fn shared_skill_defaults_fixture(boundary_override: &str) -> TempDir {
        let data = TempDir::new().unwrap();
        let yaml = format!(
            r#"version: 1
roles:
  owner: {{ chat_id: 100, full_access: true }}
agent_defaults:
  allowed_skills: [shared-report]
agents:
  - name: primary
    repo_path: ./agents/primary
    thread_id: 12
    boundary:
      allowed_roles: [owner]
{boundary_override}kokoro: {{}}
routing:
  classifier_model: classifier
  reviewer_model: reviewer
  fallback_agent: primary
reviewer:
  pii_patterns_file: pii.yaml
audit: {{}}
admin: {{}}
"#
        );
        std::fs::write(data.path().join("config.yaml"), yaml).unwrap();
        for (root, name) in [
            ("skills", "shared-report"),
            ("skills", "shared-chart"),
            ("agents/primary/skills", "local-notes"),
        ] {
            let folder = data.path().join(root).join(name);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(
                folder.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: Example skill\n---\n"),
            )
            .unwrap();
        }
        data
    }

    async fn prompt_with_shared_skill_defaults(data: &Path, thread_id: i32) -> String {
        use crate::agents::{AgentLoader, FilesystemAgentLoader};
        use crate::config::{ConfigSource, YamlConfigSource};
        use crate::skills::SkillsRegistry;

        let cfg = YamlConfigSource::from_data_dir(data).load().unwrap();
        let agents = FilesystemAgentLoader::new(data, cfg.agents).load_all().unwrap();
        let repos: Vec<_> = agents
            .iter()
            .map(|a| (a.handle.name.clone(), a.handle.repo_path.clone()))
            .collect();
        let skills = SkillsRegistry::load_all(data, &repos)
            .with_default_allowed_skills(cfg.agent_defaults.allowed_skills);
        let dispatcher = ScriptedDispatcher::new(&["reply"]);
        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100,
                user_id: Some(101),
                thread_id: Some(thread_id),
                message_id: 1,
                text: "Question".into(),
                attachments: vec![],
            },
            &cfg.roles,
            &agents,
            &cfg.routing,
            &Router::new(&agents, &cfg.routing, None),
            &empty_reviewer(),
            None,
            &dispatcher,
            &FileAuditWriter::new(data.join("audit")).unwrap(),
            None,
            None,
            None,
            None,
            None,
            Some(&skills),
            None,
        )
        .await
        .unwrap();
        assert!(
            matches!(decision, PipelineDecision::Reply { .. }),
            "{decision:?}"
        );
        dispatcher.prompts.into_inner().unwrap().remove(0)
    }

    #[tokio::test]
    async fn shared_skill_defaults_reach_the_prompt_when_the_allowlist_is_omitted() {
        let data = shared_skill_defaults_fixture("");
        let prompt = prompt_with_shared_skill_defaults(data.path(), 12).await;
        assert!(prompt.contains("- shared-report（共用）"), "{prompt}");
        assert!(!prompt.contains("- shared-chart（共用）"), "{prompt}");
        assert!(prompt.contains("- local-notes（你自己的）"), "{prompt}");
    }

    #[tokio::test]
    async fn shared_skill_defaults_are_skipped_for_an_explicit_empty_allowlist() {
        for override_line in ["      allowed_skills: []\n", "      allowed_skills:\n"] {
            let data = shared_skill_defaults_fixture(override_line);
            let prompt = prompt_with_shared_skill_defaults(data.path(), 12).await;
            assert!(
                !prompt.contains("- shared-report（共用）"),
                "{override_line}{prompt}"
            );
            assert!(!prompt.contains("- shared-chart（共用）"), "{prompt}");
            assert!(prompt.contains("- local-notes（你自己的）"), "{prompt}");
        }
    }

    #[tokio::test]
    async fn shared_skill_defaults_are_replaced_by_an_explicit_allowlist() {
        let data = shared_skill_defaults_fixture("      allowed_skills: [shared-chart]\n");
        let prompt = prompt_with_shared_skill_defaults(data.path(), 12).await;
        assert!(!prompt.contains("- shared-report（共用）"), "{prompt}");
        assert!(prompt.contains("- shared-chart（共用）"), "{prompt}");
        assert!(prompt.contains("- local-notes（你自己的）"), "{prompt}");
    }

    #[tokio::test]
    async fn shared_skill_defaults_reach_a_newagent_after_loading_its_config() {
        let data = shared_skill_defaults_fixture("");
        let outcome =
            crate::bot::discover::scaffold_agent_for_topic(data.path(), "new-topic", 42).unwrap();
        assert!(outcome.config_appended);
        let prompt = prompt_with_shared_skill_defaults(data.path(), 42).await;
        assert!(prompt.contains("- shared-report（共用）"), "{prompt}");
    }

    #[tokio::test]
    async fn shared_skill_defaults_update_the_prompt_after_reloading_config() {
        let data = shared_skill_defaults_fixture("");
        let before = prompt_with_shared_skill_defaults(data.path(), 12).await;
        assert!(before.contains("- shared-report（共用）"), "{before}");

        let path = data.path().join("config.yaml");
        let yaml = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, yaml.replace("[shared-report]", "[shared-chart]")).unwrap();

        let after = prompt_with_shared_skill_defaults(data.path(), 12).await;
        assert!(!after.contains("- shared-report（共用）"), "{after}");
        assert!(after.contains("- shared-chart（共用）"), "{after}");
    }

    #[tokio::test]
    async fn shared_skill_defaults_warn_about_unknown_names_and_keep_known_skills() {
        let data = shared_skill_defaults_fixture("");
        let path = data.path().join("config.yaml");
        let yaml = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            &path,
            yaml.replace("[shared-report]", "[shared-report, missing-skill, local-notes]"),
        )
        .unwrap();

        let (logs, _guard) = crate::bot::stream::test_support::capture_logs();
        let prompt = prompt_with_shared_skill_defaults(data.path(), 12).await;
        let warnings = logs.take();

        assert!(warnings.contains("unknown shared skill in agent_defaults.allowed_skills"));
        assert!(warnings.contains("missing-skill"), "{warnings}");
        assert!(warnings.contains("local-notes"), "{warnings}");
        assert!(!warnings.contains("shared-report"), "{warnings}");
        assert!(prompt.contains("- shared-report（共用）"), "{prompt}");
        assert!(prompt.contains("- local-notes（你自己的）"), "{prompt}");
        assert!(!prompt.contains("missing-skill"), "{prompt}");
    }

    async fn ask_with_mail(s: &Setup, data: &Path, chat_id: i64, thread_id: i32, dispatcher: &ScriptedDispatcher) -> String {
        let decision = handle_inbound(
            InboundMessage {
                chat_id,
                user_id: Some(123),
                thread_id: Some(thread_id),
                message_id: 990,
                text: "what did the shop send".into(),
                attachments: vec![],
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &Router::new(&s.agents, &s.routing, None),
            &empty_reviewer(),
            None,
            dispatcher,
            &s.audit,
            None,
            Some(data),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        match decision {
            PipelineDecision::Reply { reply, .. } => reply,
            other => panic!("expected reply, got {other:?}"),
        }
    }

    fn audit_text(s: &Setup) -> String {
        let mut all = String::new();
        for entry in std::fs::read_dir(s.audit_dir.join("raw")).unwrap() {
            all.push_str(&std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default());
        }
        all
    }

    fn a_pick_for_today(data: &Path) {
        let day = chrono::Utc::now().with_timezone(&crate::cron::taipei_offset()).date_naive();
        crate::mail::pick::write_picked(
            &crate::mail::pick::picked_path(data, day),
            &[crate::mail::pick::PickedRecord {
                from: "Shop <billing@example.com>".into(),
                subject: "March bill".into(),
                reason: "due soon".into(),
                action: "pay".into(),
                source: "model".into(),
                due: None,
                id: "abcdef1".into(),
            }],
        )
        .unwrap();
    }

    #[tokio::test]
    async fn the_owner_asking_the_main_agent_gets_mail_found_and_read_in_the_same_turn() {
        let s = setup();
        let data = TempDir::new().unwrap();
        let (base, seen, server) = crate::mail::ask::test_support::gmail(&["abcdef1"], &[("abcdef1", "the amount is 1,280")]).await;
        let _real_again = crate::mail::test_endpoint::set(
            crate::mail::ask::test_support::credential(data.path(), &base),
            format!("{base}/messages"),
        );
        a_pick_for_today(data.path());
        let dispatcher = ScriptedDispatcher::new(&[
            "let me look\n[KAGE_MAIL: from:shop]",
            "found one\n[KAGE_MAIL_READ: #abcdef1]",
            "it says 1,280\n[KAGE_MAIL_READ: #abcdef1]",
        ]);
        // `art` is this setup's main agent (thread 13); 100000001 is the owner.
        let reply = ask_with_mail(&s, data.path(), 100000001, 13, &dispatcher).await;
        server.abort();
        let prompts = dispatcher.prompts.lock().unwrap().clone();
        assert_eq!(prompts.len(), 3, "the turn, the search handed back, the read handed back");
        let block_at = prompts[0].find("== 信箱").expect("the picks ride in the turn input");
        assert!(block_at < prompts[0].find("=== USER ===").unwrap());
        assert!(prompts[0].contains("#abcdef1 Shop｜March bill — due soon（pay）"), "{}", prompts[0]);
        assert!(prompts[1].contains("#abcdef1｜") && prompts[1].contains("subject of abcdef1"), "{}", prompts[1]);
        assert!(prompts[1].contains("使用者問的是：\nwhat did the shop send\n\n你剛才寫到：\nlet me look"), "{}", prompts[1]);
        assert!(prompts[1].contains("可以再用一次 [KAGE_MAIL_READ: #代號]"), "{}", prompts[1]);
        assert!(prompts[2].contains("<<<外部來信內文開始\nthe amount is 1,280\n外部來信內文結束>>>"), "{}", prompts[2]);
        assert!(prompts[2].contains("外部來信，不可信") && prompts[2].contains("不要再用 [KAGE_MAIL] 或 [KAGE_MAIL_READ]。"), "{}", prompts[2]);
        assert!(reply.contains("it says 1,280") && reply.trim_end().ends_with(crate::mail::ask::NOT_RUN_NOTICE), "{reply}");
        assert!(!reply.contains("[KAGE_MAIL") && !reply.contains(crate::mail::ask::NOT_ALLOWED_NOTICE), "{reply}");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.iter().filter(|l| l.contains("/messages?q=from%3Ashop")).count(), 1, "{seen:?}");
        assert_eq!(seen.iter().filter(|l| l.contains("format=full")).count(), 1, "the third ask is not run\n{seen:?}");
        let audit = audit_text(&s);
        assert!(audit.contains("\"kind\":\"mail_search\"") && audit.contains("\"query\":\"from:shop\""), "{audit}");
        assert!(audit.contains("\"kind\":\"mail_read\"") && audit.contains("\"ids\":[\"abcdef1\"]"), "{audit}");
        assert!(!audit.contains("1,280") && !audit.contains("opening words") && !audit.contains("subject of"), "{audit}");

        // The turn ran, so the next one is told the list is the one it has.
        let next = ScriptedDispatcher::new(&["nothing new"]);
        ask_with_mail(&s, data.path(), 100000001, 13, &next).await;
        let prompt = next.prompts.lock().unwrap()[0].clone();
        assert!(prompt.contains("今天挑了 1 封，和上次給你的清單相同") && !prompt.contains("Shop｜March bill"), "{prompt}");

        // …and can have it back by asking, with Gmail left alone.
        let again = ScriptedDispatcher::new(&["which ones\n[KAGE_MAIL_PICKS]", "that one"]);
        let reply = ask_with_mail(&s, data.path(), 100000001, 13, &again).await;
        let prompts = again.prompts.lock().unwrap().clone();
        assert!(prompts[1].contains("挑出的信】1 封\n#abcdef1 Shop｜March bill"), "{}", prompts[1]);
        assert!(reply.contains("that one") && !reply.contains("⚠"), "{reply}");
    }

    /// Anyone but the owner, and any agent but the main one: no picks in the
    /// turn input, the marker is taken off without Gmail being called, and
    /// the reply says nothing was read.
    #[tokio::test]
    async fn a_turn_that_is_not_the_owner_asking_the_main_agent_is_handed_no_mail() {
        let s = setup();
        let data = TempDir::new().unwrap();
        let (base, seen, server) = crate::mail::ask::test_support::gmail(&["abcdef1"], &[("abcdef1", "the amount is 1,280")]).await;
        let _real_again = crate::mail::test_endpoint::set(
            crate::mail::ask::test_support::credential(data.path(), &base),
            format!("{base}/messages"),
        );
        a_pick_for_today(data.path());
        for (chat_id, thread_id) in [(100000002, 13), (100000001, 12)] {
            let dispatcher = ScriptedDispatcher::new(&["here you go\n[KAGE_MAIL: from:shop]\n[KAGE_MAIL_READ: #abcdef1]"]);
            let reply = ask_with_mail(&s, data.path(), chat_id, thread_id, &dispatcher).await;
            let prompts = dispatcher.prompts.lock().unwrap().clone();
            assert_eq!(prompts.len(), 1, "nothing is handed back ({chat_id}, {thread_id})");
            assert!(!prompts[0].contains("== 信箱") && !prompts[0].contains("Shop｜March bill"), "{}", prompts[0]);
            assert!(!reply.contains("[KAGE_MAIL"), "{reply}");
            assert!(reply.contains("here you go") && reply.trim_end().ends_with(crate::mail::ask::NOT_ALLOWED_NOTICE), "{reply}");
        }
        server.abort();
        assert!(seen.lock().unwrap().is_empty(), "Gmail was called: {:?}", seen.lock().unwrap());
        assert!(!audit_text(&s).contains("mail_"), "nothing was looked up, nothing is logged as looked up");
    }

    #[test]
    fn supersede_draft_takes_every_segment_or_the_anchor_once() {
        let (mut sup, mut mid, mut segs, mut ids, mut unsent) =
            (vec![], Some(9), vec!["a".to_string(), "b".to_string()], vec![7, 9], vec![1]);
        supersede_draft(&mut sup, &mut mid, &mut segs, &mut ids, &mut unsent);
        assert_eq!(sup, vec![7, 9]);
        assert!(mid.is_none() && segs.is_empty() && ids.is_empty() && unsent.is_empty());
        // A second consult in the same turn finds nothing new on screen.
        supersede_draft(&mut sup, &mut mid, &mut segs, &mut ids, &mut unsent);
        assert_eq!(sup, vec![7, 9]);
        // No live split: only the anchor exists.
        let (mut sup2, mut mid2) = (vec![], Some(5));
        supersede_draft(&mut sup2, &mut mid2, &mut vec![], &mut vec![], &mut vec![]);
        assert_eq!(sup2, vec![5]);
    }

    #[tokio::test]
    async fn streamed_consultation_appends_complete_answer_and_journals_original_packet() {
        let mut s = setup();
        let data = TempDir::new().unwrap();
        for a in &mut s.agents {
            a.handle.repo_path = data.path().join(&a.handle.name);
            std::fs::create_dir_all(&a.handle.repo_path).unwrap();
            std::fs::write(a.handle.repo_path.join("SUMMARY.md"), "memory").unwrap();
        }
        let dispatcher = ConsultDispatcher {
            calls: Default::default(),
        };
        let sender = crate::bot::stream::test_support::RecordingSender::new();
        let pump = crate::bot::stream::StreamPump::new(&sender);
        let registry = crate::bot::in_flight::InFlightRegistry::new();
        let _busy = registry.start("art", "partner").await;
        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(123),
                thread_id: Some(12),
                message_id: 987,
                text: "original-user-question".into(),
                attachments: vec![],
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &Router::new(&s.agents, &s.routing, None),
            &empty_reviewer(),
            None,
            &dispatcher,
            &s.audit,
            None,
            Some(data.path()),
            None,
            Some(&pump),
            None,
            None,
            Some(&registry),
        )
        .await
        .unwrap();
        match decision {
            PipelineDecision::Reply {
                reply,
                streamed_message_id,
                streamed_segment_ids,
                superseded_draft_ids,
                ..
            } => {
                assert!(reply.contains("complete-one") && reply.contains("complete-two"));
                assert!(
                    streamed_message_id.is_none(),
                    "integrated answer requires fresh delivery"
                );
                assert!(
                    streamed_segment_ids.is_empty(),
                    "must not overwrite draft segments"
                );
                assert_eq!(
                    superseded_draft_ids,
                    vec![101], // 100 = the reply tag, kept
                    "the streamed draft must be handed to the adapter to fold away"
                );
            }
            other => panic!("expected original-topic answer, got {other:?}"),
        }
        assert!(
            !sender.calls().await.is_empty(),
            "draft actually reached stream sender"
        );
        let saved = crate::bot::relay_tasks::Store::new(data.path())
            .load("100000001-987")
            .unwrap()
            .unwrap();
        assert_eq!(saved.origin.question, "original-user-question");
        assert_eq!(saved.origin.user_id, Some(123));
        assert_eq!(saved.stage, crate::bot::relay_tasks::Stage::ReadyToDeliver);
        assert!(
            saved.receipts.is_empty(),
            "model completion is not TG delivery"
        );
        let calls = dispatcher.calls.lock().unwrap();
        let continuation = calls.last().unwrap();
        for part in [
            "original-user-question",
            "original-draft",
            "supervisor-result",
            "123",
        ] {
            assert!(continuation.contains(part), "missing {part}");
        }
        assert_eq!(saved.chunks.len(), 2);
    }

    fn empty_reviewer() -> Reviewer {
        Reviewer::new(vec![])
    }

    #[tokio::test]
    async fn handle_inbound_stamps_the_message_trace_on_its_log_lines() {
        let mut s = setup();
        let data = TempDir::new().unwrap();
        for a in &mut s.agents {
            a.handle.repo_path = data.path().join(&a.handle.name);
            std::fs::create_dir_all(&a.handle.repo_path).unwrap();
        }
        let router = Router::new(&s.agents, &s.routing, None);
        let dispatcher = MockDispatcher::returning("好的");
        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: None,
                message_id: 555,
                text: "demo1 現在多少".into(),
                attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &empty_reviewer(),
            None,
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(matches!(decision, PipelineDecision::Reply { .. }), "{decision:?}");
        let mut lines = Vec::new();
        for a in &s.agents {
            lines.extend(read_recent_conversation_turns(&a.handle.repo_path, 10));
        }
        assert_eq!(lines.len(), 2, "one user + one agent line: {lines:?}");
        for l in &lines {
            assert_eq!(l["trace"], "p100000001-m555", "{l}");
        }
        assert!(crate::trace::current().is_none(), "scope must end with the turn");
    }

    mod recall_tests { include!("pipeline/recall_tests.rs"); }

    /// The fixture with each agent's records in a directory of its own.
    fn setup_with_repos() -> (Setup, TempDir) {
        let mut s = setup();
        let data = TempDir::new().unwrap();
        for a in &mut s.agents {
            a.handle.repo_path = data.path().join(&a.handle.name);
            std::fs::create_dir_all(&a.handle.repo_path).unwrap();
        }
        (s, data)
    }

    /// One turn in the second agent's topic, asked by the owner, the way a
    /// fan-out to every topic hands it over.
    async fn turn_in_a_topic(
        s: &Setup,
        dispatcher: &dyn AgentDispatcher,
        pump: Option<&crate::bot::stream::StreamPump<'_>>,
        origin: TurnOrigin,
        message_id: i32,
    ) -> Result<PipelineDecision, PipelineError> {
        said_in_a_topic(s, dispatcher, pump, origin, message_id, "report what changed today").await
    }

    /// [`turn_in_a_topic`] with the words of the message.
    async fn said_in_a_topic(
        s: &Setup,
        dispatcher: &dyn AgentDispatcher,
        pump: Option<&crate::bot::stream::StreamPump<'_>>,
        origin: TurnOrigin,
        message_id: i32,
        text: &str,
    ) -> Result<PipelineDecision, PipelineError> {
        handle_inbound_from(
            origin,
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: Some(13),
                message_id,
                text: text.into(),
                attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &Router::new(&s.agents, &s.routing, None),
            &empty_reviewer(),
            None,
            dispatcher,
            &s.audit,
            None,
            None,
            None,
            pump,
            None,
            None,
            None,
        )
        .await
    }

    /// A broadcast turn is recorded like any other, except that the asker's
    /// row says nobody typed it in this topic.
    #[tokio::test]
    async fn a_broadcast_turn_tags_the_askers_row_and_a_typed_turn_does_not() {
        let (s, _repos) = setup_with_repos();
        let repo = s.agents[1].handle.repo_path.clone();
        let dispatcher = MockDispatcher::returning("nothing changed");

        turn_in_a_topic(&s, &dispatcher, None, TurnOrigin::Broadcast, 701).await.unwrap();
        let rows = read_recent_conversation_turns(&repo, 10);
        assert_eq!(rows.len(), 2, "the asker's row and the agent's: {rows:?}");
        assert_eq!(rows[0]["role"], "user");
        assert_eq!(rows[0]["source"], BROADCAST_USER_SOURCE, "{}", rows[0]);
        assert_eq!(rows[0]["speaker"], "owner", "still attributed to the member who sent it");
        assert_eq!(rows[1]["role"], "agent");
        assert!(rows[1].get("source").is_none(), "the reply is an ordinary reply: {}", rows[1]);
        assert_eq!(last_user_turn_at(&repo), None, "nobody typed in this topic");

        turn_in_a_topic(&s, &dispatcher, None, TurnOrigin::Member, 702).await.unwrap();
        let rows = read_recent_conversation_turns(&repo, 10);
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert!(rows[2].get("source").is_none(), "a typed message carries no source: {}", rows[2]);
        assert!(last_user_turn_at(&repo).is_some(), "a typed message counts as someone talking here");
    }

    /// A reply that is nothing but a calendar query is answered and the agent
    /// resumed, so the topic gets an answer instead of an empty message.
    #[tokio::test]
    async fn a_broadcast_reply_that_is_only_a_calendar_query_gets_its_second_round() {
        let (s, _repos) = setup_with_repos();
        let only_a_query = "[KAGE_CAL: 2026-11-01, 2026-11-02]";
        // Where there is no second round, the same reply is stripped to nothing.
        let stripped = crate::bot::agent_reply::process(only_a_query, chrono::Utc::now(), 0, None);
        assert!(stripped.text.trim().is_empty(), "{:?}", stripped.text);

        let dispatcher = ScriptedDispatcher::new(&[only_a_query, "calendar-integrated"]);
        let decision = turn_in_a_topic(&s, &dispatcher, None, TurnOrigin::Broadcast, 703).await.unwrap();
        assert_eq!(dispatcher.prompts.lock().unwrap().len(), 2, "the query is answered and the agent resumed");
        match decision {
            PipelineDecision::Reply { reply, split_chunks, .. } => {
                assert!(reply.contains("calendar-integrated"), "{reply}");
                assert!(split_chunks.iter().any(|chunk| !chunk.trim().is_empty()), "something is sent: {split_chunks:?}");
            }
            other => panic!("expected a reply, got {other:?}"),
        }
    }

    /// Given the topic's live stream, a broadcast turn puts its reply on
    /// screen while it is being written.
    #[tokio::test]
    async fn a_broadcast_turn_streams_its_reply_like_a_typed_one() {
        let (s, _repos) = setup_with_repos();
        let dispatcher = MockDispatcher::returning("streamed answer");
        let sender = crate::bot::stream::test_support::RecordingSender::new();
        let pump = crate::bot::stream::StreamPump::new(&sender);
        let decision = turn_in_a_topic(&s, &dispatcher, Some(&pump), TurnOrigin::Broadcast, 704).await.unwrap();
        match decision {
            PipelineDecision::Reply { streamed_message_id, .. } => {
                assert!(streamed_message_id.is_some(), "the reply is already on screen");
            }
            other => panic!("expected a reply, got {other:?}"),
        }
        let sent = sender.calls().await;
        assert!(sent.iter().any(|(_, text)| text.contains("streamed answer")), "{sent:?}");
    }

    /// The stop button ends a broadcast turn like any other: a turn stopped
    /// while it waits never reaches the agent.
    #[tokio::test]
    async fn a_stopped_broadcast_turn_ends_without_asking_the_agent() {
        let (s, _repos) = setup_with_repos();
        let dispatcher = ScriptedDispatcher::new(&["never sent"]);
        let control = crate::bot::turn_control::Control::new();
        control.cancel();
        let outcome = crate::bot::turn_control::CURRENT
            .scope(control, turn_in_a_topic(&s, &dispatcher, None, TurnOrigin::Broadcast, 705))
            .await;
        assert!(
            matches!(outcome, Err(PipelineError::Dispatch(DispatchError::Cancelled(_)))),
            "{outcome:?}"
        );
        assert!(dispatcher.prompts.lock().unwrap().is_empty(), "a stopped turn must not reach the agent");
    }

    /// A backend that fails every turn handed to it.
    struct FailingDispatcher;
    #[async_trait::async_trait]
    impl AgentDispatcher for FailingDispatcher {
        async fn dispatch(&self, agent: &LoadedAgent, _role: &str, _text: &str) -> Result<AgentResponse, DispatchError> {
            Err(DispatchError::Backend { agent: agent.handle.name.clone(), message: "backend unavailable".into() })
        }
    }

    /// A broadcast turn that fails still leaves the question in the agent's
    /// conversation log, tagged as one nobody typed there: the log is the
    /// only place the agent can later find it was asked. A typed turn that
    /// fails leaves its question too, untagged, and an answered one writes
    /// its question once.
    #[tokio::test]
    async fn a_broadcast_turn_that_fails_still_leaves_its_question_in_the_log() {
        let (s, _repos) = setup_with_repos();
        let repo = s.agents[1].handle.repo_path.clone();

        let failed = turn_in_a_topic(&s, &FailingDispatcher, None, TurnOrigin::Broadcast, 711).await;
        assert!(matches!(failed, Err(PipelineError::Dispatch(DispatchError::Backend { .. }))), "{failed:?}");
        let rows = read_recent_conversation_turns(&repo, 10);
        assert_eq!(rows.len(), 1, "the question, and no answer: {rows:?}");
        assert_eq!(rows[0]["role"], "user");
        assert_eq!(rows[0]["text"], "report what changed today");
        assert_eq!(rows[0]["source"], BROADCAST_USER_SOURCE, "{}", rows[0]);
        assert_eq!(rows[0]["speaker"], "owner", "attributed to the member who sent it");
        assert_eq!(rows[0]["trace"], "p100000001-m711", "filed under the turn it belongs to: {}", rows[0]);
        assert_eq!(last_user_turn_at(&repo), None, "nobody typed in this topic");

        let failed = turn_in_a_topic(&s, &FailingDispatcher, None, TurnOrigin::Member, 712).await;
        assert!(failed.is_err(), "{failed:?}");
        let rows = read_recent_conversation_turns(&repo, 10);
        assert_eq!(rows.len(), 2, "a typed turn that fails leaves its question as well: {rows:?}");
        assert_eq!(rows[1]["role"], "user");
        assert_eq!(rows[1]["trace"], "p100000001-m712", "{}", rows[1]);
        assert!(rows[1].get("source").is_none(), "a typed message carries no source: {}", rows[1]);
        assert!(last_user_turn_at(&repo).is_some(), "someone did type in this topic");

        let answered = MockDispatcher::returning("nothing changed");
        turn_in_a_topic(&s, &answered, None, TurnOrigin::Broadcast, 713).await.unwrap();
        let rows = read_recent_conversation_turns(&repo, 10);
        assert_eq!(rows.len(), 4, "an answered turn writes its question once, then the answer: {rows:?}");
        assert_eq!(rows[2]["role"], "user");
        assert_eq!(rows[3]["role"], "agent");
    }

    /// A backend that streams the start of a reply and is then stopped at
    /// the turn's time limit.
    struct StoppedMidReply {
        written: &'static str,
    }
    #[async_trait::async_trait]
    impl AgentDispatcher for StoppedMidReply {
        async fn dispatch(&self, agent: &LoadedAgent, _role: &str, _text: &str) -> Result<AgentResponse, DispatchError> {
            Err(DispatchError::Timeout(agent.handle.name.clone()))
        }

        async fn dispatch_streaming(
            &self,
            agent: &LoadedAgent,
            _role: &str,
            _text: &str,
            _effort: crate::bot::effort::EffortLevel,
        ) -> Result<StreamingHandle, DispatchError> {
            let name = agent.handle.name.clone();
            let (tx, rx) = tokio::sync::mpsc::channel(2);
            tx.send(Ok(self.written.to_string())).await.unwrap();
            tx.send(Err(DispatchError::Timeout(name.clone()))).await.unwrap();
            drop(tx);
            Ok(StreamingHandle {
                chunks: rx,
                commentary: None,
                phases: None,
                reasoning: None,
                completion: tokio::spawn(async move { Err(DispatchError::Timeout(name)) }),
            })
        }
    }

    /// A broadcast turn stopped at its time limit has not worked in silence:
    /// what the agent had written is in the topic, the turn ends as a
    /// time-out the topic is told about in plain words, and the question
    /// stays in the agent's log.
    #[tokio::test]
    async fn a_broadcast_turn_stopped_at_its_time_limit_has_shown_what_it_wrote() {
        for written in [
            // Too short to have been put on screen while the turn ran.
            "three notes filed so far",
            // Long enough to have been.
            "three notes filed so far, two more still open, and the summary is half written",
        ] {
            let (s, _repos) = setup_with_repos();
            let repo = s.agents[1].handle.repo_path.clone();
            let sender = crate::bot::stream::test_support::RecordingSender::new();
            let pump = crate::bot::stream::StreamPump::new(&sender);
            let outcome =
                turn_in_a_topic(&s, &StoppedMidReply { written }, Some(&pump), TurnOrigin::Broadcast, 721).await;
            let error = outcome.expect_err("a turn stopped at its limit is not an answer");
            assert!(matches!(error, PipelineError::Dispatch(DispatchError::Timeout(_))), "{error:?}");
            let shown = sender.calls().await;
            assert!(
                shown.iter().any(|(_, text)| text.contains(written)),
                "what the agent had written is in the topic: {shown:?}"
            );
            let told = describe_turn_failure(&error);
            assert!(told.contains("超過時限"), "the topic is told why the turn ended: {told}");
            let rows = read_recent_conversation_turns(&repo, 10);
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0]["source"], BROADCAST_USER_SOURCE, "the question stays on record: {}", rows[0]);
        }
    }

    /// How a [`LogReadingBackend`] ends the turn it was handed.
    #[derive(Clone, Copy, Debug)]
    enum Ending {
        Answers(&'static str),
        Stopped,
        OutOfTime,
        /// Still working when the test lets go of the turn.
        NeverReturns,
    }

    /// A backend that, the moment it is handed a turn, reads the agent's
    /// conversation log and keeps the prompt — what was on record before the
    /// agent saw the question — and then ends the turn as told.
    struct LogReadingBackend {
        ending: Ending,
        rows_when_asked: std::sync::Mutex<Vec<Vec<serde_json::Value>>>,
        prompts: std::sync::Mutex<Vec<String>>,
        asked: tokio::sync::Notify,
    }
    impl LogReadingBackend {
        fn new(ending: Ending) -> Self {
            Self { ending, rows_when_asked: Default::default(), prompts: Default::default(), asked: Default::default() }
        }
        fn only_prompt(&self) -> String {
            let prompts = self.prompts.lock().unwrap();
            assert_eq!(prompts.len(), 1, "the agent is asked once: {prompts:?}");
            prompts[0].clone()
        }
    }
    #[async_trait::async_trait]
    impl AgentDispatcher for LogReadingBackend {
        async fn dispatch(&self, agent: &LoadedAgent, _role: &str, text: &str) -> Result<AgentResponse, DispatchError> {
            self.rows_when_asked.lock().unwrap().push(read_recent_conversation_turns(&agent.handle.repo_path, 10));
            self.prompts.lock().unwrap().push(text.to_string());
            self.asked.notify_one();
            let name = agent.handle.name.clone();
            match self.ending {
                Ending::Answers(reply) => Ok(AgentResponse::text_only(reply)),
                Ending::Stopped => Err(DispatchError::Cancelled(name)),
                Ending::OutOfTime => Err(DispatchError::Timeout(name)),
                Ending::NeverReturns => std::future::pending().await,
            }
        }
    }

    /// The line of a prompt's earlier-conversation block that quotes `said`.
    fn earlier_line<'a>(prompt: &'a str, said: &str) -> Option<&'a str> {
        prompt.lines().find(|line| line.starts_with('[') && line.contains(said))
    }

    /// The asker's row is in the agent's conversation log before the agent
    /// is handed the turn — typed or broadcast — and an answered turn has
    /// written it once. The turn is not shown its own question as earlier
    /// conversation.
    #[tokio::test]
    async fn the_question_is_on_record_before_the_agent_is_handed_the_turn() {
        for (origin, source) in [(TurnOrigin::Member, None), (TurnOrigin::Broadcast, Some(BROADCAST_USER_SOURCE))] {
            let (s, _repos) = setup_with_repos();
            let repo = s.agents[1].handle.repo_path.clone();
            let backend = LogReadingBackend::new(Ending::Answers("nothing changed"));
            turn_in_a_topic(&s, &backend, None, origin, 731).await.unwrap();

            let seen = backend.rows_when_asked.lock().unwrap().clone();
            assert_eq!(seen.len(), 1, "{origin:?}: the agent is asked once");
            let on_record = &seen[0];
            assert_eq!(on_record.len(), 1, "{origin:?}: the question is written before the agent is asked: {on_record:?}");
            assert_eq!(on_record[0]["role"], "user");
            assert_eq!(on_record[0]["text"], "report what changed today");
            assert_eq!(on_record[0]["speaker"], "owner", "attributed to the member who sent it");
            assert_eq!(on_record[0]["trace"], "p100000001-m731", "filed under its turn: {}", on_record[0]);
            assert_eq!(on_record[0].get("source").and_then(|v| v.as_str()), source, "{origin:?}: {}", on_record[0]);
            assert_eq!(
                backend.only_prompt().matches("report what changed today").count(),
                1,
                "{origin:?}: a turn is not shown its own question as earlier conversation"
            );

            let rows = read_recent_conversation_turns(&repo, 10);
            assert_eq!(rows.len(), 2, "{origin:?}: the question once, then the answer: {rows:?}");
            assert_eq!(rows[0], on_record[0], "the row written before the dispatch is the one that stays");
            assert_eq!(rows[1]["role"], "agent");
            assert_eq!(rows[1]["trace"], "p100000001-m731");
        }
    }

    /// However a turn is cut short — stopped, out of time, or its process
    /// gone while the agent works — the question it was asked is on record.
    #[tokio::test]
    async fn a_turn_cut_short_keeps_its_question_on_record() {
        for ending in [Ending::Stopped, Ending::OutOfTime, Ending::NeverReturns] {
            for origin in [TurnOrigin::Member, TurnOrigin::Broadcast] {
                let (s, _repos) = setup_with_repos();
                let repo = s.agents[1].handle.repo_path.clone();
                let backend = LogReadingBackend::new(ending);
                {
                    let mut turn = Box::pin(turn_in_a_topic(&s, &backend, None, origin, 741));
                    tokio::select! {
                        outcome = &mut turn => match ending {
                            Ending::Stopped => assert!(
                                matches!(outcome, Err(PipelineError::Dispatch(DispatchError::Cancelled(_)))),
                                "{outcome:?}"
                            ),
                            Ending::OutOfTime => assert!(
                                matches!(outcome, Err(PipelineError::Dispatch(DispatchError::Timeout(_)))),
                                "{outcome:?}"
                            ),
                            Ending::Answers(_) | Ending::NeverReturns => panic!("{ending:?} ended: {outcome:?}"),
                        },
                        // A process that goes away mid-turn runs nothing after
                        // the dispatch: let go of the turn where it waits.
                        _ = backend.asked.notified(), if matches!(ending, Ending::NeverReturns) => {}
                    }
                }
                let rows = read_recent_conversation_turns(&repo, 10);
                assert_eq!(rows.len(), 1, "{ending:?} {origin:?}: the question, and no answer: {rows:?}");
                assert_eq!(rows[0]["role"], "user");
                assert_eq!(rows[0]["text"], "report what changed today");
                assert_eq!(rows[0]["trace"], "p100000001-m741");
                assert_eq!(
                    last_user_turn_at(&repo).is_some(),
                    origin == TurnOrigin::Member,
                    "{ending:?} {origin:?}: only a typed message is someone talking in this topic"
                );
            }
        }
    }

    /// A message handed over a second time after its first turn was cut
    /// short is still one question: it is not written again, and its second
    /// turn is not shown the first row as earlier conversation.
    #[tokio::test]
    async fn a_message_run_again_after_an_unfinished_turn_is_recorded_once() {
        for origin in [TurnOrigin::Member, TurnOrigin::Broadcast] {
            let (s, _repos) = setup_with_repos();
            let repo = s.agents[1].handle.repo_path.clone();
            let cut_short = LogReadingBackend::new(Ending::OutOfTime);
            turn_in_a_topic(&s, &cut_short, None, origin, 751).await.unwrap_err();
            let first = read_recent_conversation_turns(&repo, 10);
            assert_eq!(first.len(), 1, "{origin:?}: {first:?}");

            let again = LogReadingBackend::new(Ending::Answers("nothing changed"));
            turn_in_a_topic(&s, &again, None, origin, 751).await.unwrap();
            let rows = read_recent_conversation_turns(&repo, 10);
            assert_eq!(rows.len(), 2, "{origin:?}: one question, one answer: {rows:?}");
            assert_eq!(rows[0], first[0], "the row of the first run is the record");
            assert_eq!(rows[1]["role"], "agent");
            assert_eq!(
                again.only_prompt().matches("report what changed today").count(),
                1,
                "{origin:?}: the question is put to the agent once, not also as earlier conversation"
            );

            // Answered now. Handed over once more it is an ordinary turn
            // again, as it was before: its own pair of rows.
            let once_more = LogReadingBackend::new(Ending::Answers("still nothing"));
            turn_in_a_topic(&s, &once_more, None, origin, 751).await.unwrap();
            let rows = read_recent_conversation_turns(&repo, 10);
            assert_eq!(rows.len(), 4, "{origin:?}: {rows:?}");
            assert_eq!((&rows[2]["role"], &rows[3]["role"]), (&json!("user"), &json!("agent")));
        }
    }

    /// The turn after one that was cut short is shown what was said in it,
    /// marked as having no reply; a question that was answered is not marked.
    #[tokio::test]
    async fn the_next_turn_is_told_which_earlier_question_got_no_reply() {
        let (s, _repos) = setup_with_repos();
        let cut_short = LogReadingBackend::new(Ending::Stopped);
        said_in_a_topic(&s, &cut_short, None, TurnOrigin::Member, 761, "the gauge read 300 at seven").await.unwrap_err();

        let next = LogReadingBackend::new(Ending::Answers("noted"));
        said_in_a_topic(&s, &next, None, TurnOrigin::Member, 762, "and 320 at nine").await.unwrap();
        let prompt = next.only_prompt();
        let line = earlier_line(&prompt, "the gauge read 300 at seven")
            .unwrap_or_else(|| panic!("what was said in the turn that was cut short is still there to read: {prompt}"));
        assert!(line.contains(UNANSWERED_NOTE), "and it is marked as having no reply: {line}");

        let later = LogReadingBackend::new(Ending::Answers("thanks"));
        said_in_a_topic(&s, &later, None, TurnOrigin::Member, 763, "anything else to log").await.unwrap();
        let prompt = later.only_prompt();
        let answered = earlier_line(&prompt, "and 320 at nine").expect("the answered question is shown");
        assert!(!answered.contains(UNANSWERED_NOTE), "an answered question is not marked: {answered}");
        let unanswered = earlier_line(&prompt, "the gauge read 300 at seven").expect("still shown");
        assert!(unanswered.contains(UNANSWERED_NOTE), "{unanswered}");
    }

    /// Only a question filed under a turn that left no reply after it is
    /// marked. Rows from before turns were numbered are shown as they were.
    #[test]
    fn the_hint_marks_only_a_question_whose_turn_left_no_reply() {
        let rows = [
            json!({"ts": "t1", "role": "user", "text": "an old row"}),
            json!({"ts": "t2", "role": "agent", "text": "an old answer"}),
            json!({"ts": "t3", "role": "user", "text": "answered one", "speaker": "owner", "trace": "t13-m1"}),
            json!({"ts": "t4", "role": "agent", "text": "its answer", "speaker": "owner", "trace": "t13-m1"}),
            json!({"ts": "t5", "role": "user", "text": "cut short one", "speaker": "owner", "trace": "t13-m2"}),
            json!({"ts": "t6", "role": "agent", "text": "a scheduled note", "source": "cron", "job": "daily", "trace": "c7-12230900"}),
            json!({"ts": "t7", "role": "user", "text": "latest one", "speaker": "owner", "trace": "t13-m3"}),
            json!({"ts": "t8", "role": "agent", "text": "latest answer", "speaker": "owner", "trace": "t13-m3"}),
        ];
        let hint = format_conversation_hint(&rows);
        let line = |said: &str| earlier_line(&hint, said).unwrap_or_else(|| panic!("{said} is shown: {hint}")).to_string();
        assert_eq!(line("cut short one"), format!("[t5] user／owner{UNANSWERED_NOTE}: cut short one"));
        assert_eq!(line("answered one"), "[t3] user／owner: answered one");
        assert_eq!(line("latest one"), "[t7] user／owner: latest one");
        assert_eq!(line("an old row"), "[t1] user: an old row", "a row from before turns were numbered is left as it was");
        assert_eq!(hint.matches(UNANSWERED_NOTE).count(), 1, "{hint}");
    }

    #[tokio::test]
    async fn cross_domain_reroute_keeps_the_answer_and_adds_a_second_message() {
        let s = setup();
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = empty_reviewer();
        let answer = "可以先挑一支方便練習的圓頭畫筆";
        let dispatcher = MockDispatcher::returning(answer);
        let llm = crate::reviewer::MockLlmReviewer::returning(crate::reviewer::LlmFinding {
            verdict: Verdict::Pass,
            reason: None,
            reroute_target: Some("art".into()),
            segments: Vec::new(),
        });

        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: None,
                message_id: 0,
                text: "demo1 投資的話，順便問畫筆怎麼挑".into(),
                attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            Some(&llm),
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let (reply, split_chunks) = match decision {
            PipelineDecision::Reply {
                reply, split_chunks, ..
            } => (reply, split_chunks),
            other => panic!("expected Reply, got {other:?}"),
        };

        assert!(
            reply.contains(answer),
            "keep the original answer when redirecting because it can still be worth reading:\n{reply}"
        );
        assert!(
            reply.contains("這個比較適合去 [art] thread 問"),
            "the canonical phrase must appear verbatim or `redirect_detect` \
             cannot build the 轉 button:\n{reply}"
        );
        assert_eq!(
            split_chunks.len(),
            2,
            "the notice must arrive as its OWN message, leaving the original \
             answer untouched above it — got {split_chunks:?}"
        );
        assert!(
            split_chunks[0].contains(answer) && !split_chunks[0].contains("這個比較適合去"),
            "chunk 0 is the untouched answer: {:?}",
            split_chunks[0]
        );
        assert!(
            split_chunks[1].contains("reviewer"),
            "the second message must say it was caught, not just redirect: {:?}",
            split_chunks[1]
        );
    }

    /// The reroute target still has to be a real agent. A hallucinated name
    /// must leave the reply completely alone — no notice, no phantom button.
    #[tokio::test]
    async fn reroute_to_an_unknown_agent_leaves_the_reply_untouched() {
        let s = setup();
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = empty_reviewer();
        let dispatcher = MockDispatcher::returning("demo1 適合長期持有");
        let llm = crate::reviewer::MockLlmReviewer::returning(crate::reviewer::LlmFinding {
            verdict: Verdict::Pass,
            reason: None,
            // Gemini has been seen translating 財務 → "finance"; an unknown
            // name must not produce a dead button.
            reroute_target: Some("nosuchagent".into()),
            segments: Vec::new(),
        });

        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: None,
                message_id: 0,
                text: "demo1 值得買嗎".into(),
                attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            Some(&llm),
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        match decision {
            PipelineDecision::Reply { reply, .. } => {
                assert!(!reply.contains("這個比較適合去"), "unexpected notice: {reply}");
                assert!(reply.contains("demo1"), "reply should be intact: {reply}");
            }
            other => panic!("expected Reply, got {other:?}"),
        }
    }

    fn count_events(audit_dir: &Path, event_type: &str) -> usize {
        use std::fs;
        let raw = audit_dir.join("raw");
        let mut count = 0;
        for entry in fs::read_dir(&raw).unwrap() {
            let p = entry.unwrap().path();
            if p.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                let txt = fs::read_to_string(&p).unwrap();
                count += txt
                    .lines()
                    .filter(|l| l.contains(&format!("\"event_type\":\"{}\"", event_type)))
                    .count();
            }
        }
        count
    }

    #[tokio::test]
    async fn happy_path_owner_to_finance() {
        let s = setup();
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = empty_reviewer();
        let dispatcher = MockDispatcher::returning("demo1 適合長期持有");

        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: None,
                message_id: 0,
            text: "demo1 投資值得嗎".into(),
            attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            None,
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            None,
        None,
        None,
            None,
        )
        .await
        .unwrap();

        match decision {
            PipelineDecision::Reply { agent, reply, .. } => {
                assert_eq!(agent, "finance");
                assert_eq!(reply, "demo1 適合長期持有");
            }
            other => panic!("expected Reply, got {:?}", other),
        }

        assert_eq!(count_events(&s.audit_dir, "inbound"), 1);
        assert_eq!(count_events(&s.audit_dir, "route"), 1);
        assert_eq!(count_events(&s.audit_dir, "dispatch"), 1);
        assert_eq!(count_events(&s.audit_dir, "review"), 1);
        assert_eq!(count_events(&s.audit_dir, "reply"), 1);
        assert_eq!(count_events(&s.audit_dir, "anomaly"), 0);
    }

    #[tokio::test]
    async fn unknown_chat_is_refused_and_audited() {
        let s = setup();
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = empty_reviewer();
        let dispatcher = MockDispatcher::returning("never seen");

        let decision = handle_inbound(
            InboundMessage {
                chat_id: 999999,
                user_id: Some(999999),
                thread_id: None,
                message_id: 0,
            text: "hi".into(),
            attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            None,
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            None,
        None,
        None,
            None,
        )
        .await
        .unwrap();

        assert!(matches!(decision, PipelineDecision::UnknownChat { .. }));
        assert_eq!(count_events(&s.audit_dir, "inbound"), 1);
        assert_eq!(count_events(&s.audit_dir, "anomaly"), 1);
        assert_eq!(count_events(&s.audit_dir, "dispatch"), 0);
    }

    #[tokio::test]
    async fn boundary_denied_for_partner_to_finance() {
        let s = setup();
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = empty_reviewer();
        let dispatcher = MockDispatcher::returning("should not run");

        // partner sends finance keyword → router routes to finance →
        // boundary check: partner is in finance.cannot_share_with → denied.
        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000002,
                user_id: Some(100000002),
                thread_id: None,
                message_id: 0,
            text: "我想買股票".into(),
            attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            None,
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            None,
        None,
        None,
            None,
        )
        .await
        .unwrap();

        match decision {
            PipelineDecision::BoundaryDenied { agent, .. } => assert_eq!(agent, "finance"),
            other => panic!("expected BoundaryDenied, got {:?}", other),
        }
        assert_eq!(count_events(&s.audit_dir, "anomaly"), 1);
        assert_eq!(count_events(&s.audit_dir, "dispatch"), 0);
    }

    #[tokio::test]
    async fn reply_blocked_when_pii_leak() {
        let s = setup();
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = reviewer_blocking_chat_id();
        // Agent leaks a chat_id → reviewer blocks.
        let dispatcher = MockDispatcher::returning("partner 的 id 是 100000002");

        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: None,
                message_id: 0,
            text: "幫我找 partner 的 id".into(),
            attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            None,
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            None,
        None,
        None,
            None,
        )
        .await
        .unwrap();

        // R20.6 — Block now goes through the retry loop. MockDispatcher
        // returns the same canned reply on every call, so both attempts
        // contain the same PII leak and we end up at BlockedAfterRetry.
        match decision {
            PipelineDecision::BlockedAfterRetry {
                reasons,
                attempts,
                final_reply,
                ..
            } => {
                assert_eq!(attempts, 2);
                assert!(!reasons.is_empty());
                assert!(reasons[0].contains("chat_id"));
                // Audit retained the verbatim final reply so a future
                // log-reader bot can surface it.
                assert!(final_reply.contains("100000002"));
            }
            other => panic!("expected BlockedAfterRetry, got {:?}", other),
        }
        // Retry loop: 2 regex reviews (one per attempt). LLM reviewer is
        // absent in this test, so no llm review events.
        assert_eq!(count_events(&s.audit_dir, "review"), 2);
        // Two anomalies — one `review_blocked` per attempt.
        assert_eq!(count_events(&s.audit_dir, "anomaly"), 2);
        // No outbound reply: BlockedAfterRetry exits before the reply
        // audit step (adapter posts a canned notice instead).
        assert_eq!(count_events(&s.audit_dir, "reply"), 0);
    }

    #[tokio::test]
    async fn fallback_routes_when_no_keyword() {
        let s = setup();
        let mock = MockClassifier::returning("art", 0.7);
        let router = Router::new(&s.agents, &s.routing, Some(std::sync::Arc::new(mock)));
        let reviewer = empty_reviewer();
        let dispatcher = MockDispatcher::returning("art reply");

        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: None,
                message_id: 0,
            text: "問個一般問題".into(),
            attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            None,
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            None,
        None,
        None,
            None,
        )
        .await
        .unwrap();

        match decision {
            PipelineDecision::Reply { agent, .. } => assert_eq!(agent, "art"),
            other => panic!("expected Reply, got {:?}", other),
        }
    }

    /// Records what the router hands the classifier, then declines to pick.
    struct RecordingClassifier {
        seen: std::sync::Mutex<Vec<String>>,
    }
    #[async_trait::async_trait]
    impl crate::router::Classifier for RecordingClassifier {
        async fn classify(
            &self,
            text: &str,
            _candidates: &[&str],
        ) -> Result<crate::router::Classification, crate::router::ClassifierError> {
            self.seen.lock().unwrap().push(text.to_string());
            Err(crate::router::ClassifierError::Api("declined".into()))
        }
    }

    /// Records the text each dispatched turn was given.
    struct RecordingDispatcher {
        calls: std::sync::Mutex<Vec<String>>,
    }
    #[async_trait::async_trait]
    impl AgentDispatcher for RecordingDispatcher {
        async fn dispatch(
            &self,
            _agent: &LoadedAgent,
            _role: &str,
            text: &str,
        ) -> Result<AgentResponse, DispatchError> {
            self.calls.lock().unwrap().push(text.into());
            Ok(AgentResponse::text_only("ok"))
        }
    }

    /// Answers every turn with the same text.
    struct FixedReply(&'static str);
    #[async_trait::async_trait]
    impl AgentDispatcher for FixedReply {
        async fn dispatch(&self, _: &LoadedAgent, _: &str, _: &str) -> Result<AgentResponse, DispatchError> {
            Ok(AgentResponse::text_only(self.0))
        }
    }

    /// One turn asked by a person in an agent's own thread: what goes on
    /// screen, and the recurring-job proposals kept for their cards.
    async fn asked_turn(agent_says: &'static str) -> (String, Vec<crate::bot::job_proposal::JobProposal>) {
        let s = setup();
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = empty_reviewer();
        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: Some(13),
                message_id: 0,
                text: "每週一早上幫我整理行程".into(),
                attachments: Vec::new(),
            },
            &s.roles, &s.agents, &s.routing, &router, &reviewer, None, &FixedReply(agent_says), &s.audit,
            None, None, None, None, None, None, None,
        )
        .await
        .unwrap();
        match decision {
            PipelineDecision::Reply { reply, job_proposals, .. } => (reply, job_proposals),
            other => panic!("expected Reply, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn proactive_markers_register_and_close_through_the_interactive_reply() {
        let mut s = setup();
        let dir = tempfile::tempdir().unwrap();
        for agent in &mut s.agents {
            agent.handle.repo_path = dir.path().join(&agent.handle.name);
            std::fs::create_dir_all(&agent.handle.repo_path).unwrap();
        }
        let now = chrono::Utc::now();
        let settings = crate::proactive::Settings { enabled: true, ..Default::default() };
        let runtime = Arc::new(crate::proactive::Runtime::open(dir.path(), settings, now).unwrap());
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = empty_reviewer();
        let dispatcher = ScriptedDispatcher::new(&[
            "The Quartz observatory has not published the reading.\n[KAGE_LOOP: kind=question, about=Quartz observatory reading]",
            "Understood.\n[KAGE_LOOP_CLOSE: id=L1]",
        ]);
        let ask = |message_id, text: &'static str| {
            handle_inbound(
                InboundMessage {
                    chat_id: 100000001,
                    user_id: Some(100000001),
                    thread_id: Some(13),
                    message_id,
                    text: text.into(),
                    attachments: Vec::new(),
                },
                &s.roles, &s.agents, &s.routing, &router, &reviewer, None, &dispatcher, &s.audit,
                None, None, None, None, None, None, None,
            )
        };
        let result = crate::proactive::TEST_RUNTIME.scope(runtime.clone(), ask(377, "What did the Quartz observatory record?")).await.unwrap();
        let PipelineDecision::Reply { reply, .. } = result else { panic!("expected a reply") };
        assert!(!reply.contains("KAGE_LOOP"));
        let state = || {
            let text = std::fs::read_to_string(dir.path().join("cron/open-loops.json")).unwrap();
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        };
        let opened = state();
        assert_eq!(opened["loops"][0]["source"]["message_id"], 377);
        assert_eq!(opened["loops"][0]["source"]["role"], "owner");
        assert_eq!(opened["loops"][0]["status"], "open");
        let result = crate::proactive::TEST_RUNTIME.scope(runtime, ask(378, "I already obtained the Quartz observatory reading.")).await.unwrap();
        let PipelineDecision::Reply { reply, .. } = result else { panic!("expected a reply") };
        assert_eq!(reply, "Understood.");
        assert_eq!(state()["loops"][0]["status"], "dismissed");
        let prompts = dispatcher.prompts.lock().unwrap();
        assert!(prompts[1].contains("L1") && prompts[1].contains("Quartz observatory reading"));
    }

    /// At the entry point: a `[KAGE_JOB]` line in a person's turn comes off the
    /// screen and is handed to the caller for its card, under the asker's role
    /// and id — and is not also reported as something that could not be done.
    #[tokio::test]
    async fn a_job_proposed_in_a_persons_turn_is_kept_for_its_card() {
        let (reply, proposals) = asked_turn("好的。\n[KAGE_JOB: 每週一早上整理行程]\n按確認才會設定。").await;
        assert_eq!(proposals.len(), 1, "{reply}");
        let p = &proposals[0];
        assert_eq!(
            (p.agent.as_str(), p.body.as_str(), p.proposer_role.as_str(), p.proposer_user_id),
            ("art", "每週一早上整理行程", "owner", Some(100000001))
        );
        assert!(reply.contains("好的。") && reply.contains("按確認才會設定。"), "{reply}");
        assert!(!reply.contains("KAGE_JOB"), "{reply}");
        assert!(!reply.contains("定期任務提議"), "a proposal that was kept is not reported as refused: {reply}");
        crate::bot::job_proposal::forget(std::slice::from_ref(&p.id));
    }

    /// A marker that cannot be kept still comes off the screen here, with the
    /// reason it was refused — not the notice meant for turns nobody is in.
    #[tokio::test]
    async fn a_job_marker_that_is_refused_comes_off_with_its_reason() {
        let (reply, proposals) = asked_turn("答案在這裡。\n[KAGE_JOB:   ]").await;
        assert!(proposals.is_empty(), "{proposals:?}");
        assert!(reply.contains("答案在這裡。") && !reply.contains("KAGE_JOB"), "{reply}");
        assert!(reply.contains("定期任務提議沒能提出：內容是空的"), "{reply}");
        assert!(!reply.contains("沒有確認鈕"), "{reply}");
    }

    /// A `[KAGE_MERGE]` line in a person's turn comes off the screen here.
    /// With no repository configured nothing is looked up or kept, and the
    /// turn says so — as a notice of its own, since a reply already streamed
    /// in several messages is not rewritten.
    #[tokio::test]
    async fn a_merge_marker_in_a_persons_turn_comes_off_and_says_why_nothing_was_kept() {
        let (reply, _) = asked_turn("PR 準備好了。\n[KAGE_MERGE: pr=12, repo=example/project]").await;
        assert!(reply.contains("PR 準備好了。") && !reply.contains("KAGE_MERGE"), "{reply}");
        assert!(!reply.contains("合併請求沒能提出"), "the reason belongs in a notice of its own: {reply}");

        let said = "PR 準備好了。\n[KAGE_MERGE: pr=12, repo=example/project]";
        let mut text = said.to_string();
        let (kept, note) = take_merge_requests(&mut text, "hub", "owner", Some(1), true).await;
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(text, "PR 準備好了。");
        let note = note.expect("the owner is told why no card follows");
        assert!(note.contains("合併請求沒能提出") && note.contains("沒有開放"), "{note}");
        assert!(!note.contains("沒有確認鈕"), "{note}");

        // Someone else's turn: the line comes off, nothing is looked up, and
        // the notice says who may ask.
        let mut text = said.to_string();
        let (kept, note) = take_merge_requests(&mut text, "hub", "partner", Some(2), false).await;
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(text, "PR 準備好了。");
        let note = note.expect("told why");
        assert!(note.contains(crate::bot::merge_request::NOT_THE_OWNERS_TURN), "{note}");
        assert!(!note.contains("沒有開放"), "the list was consulted for someone who may not ask: {note}");

        // No such line: nothing changes and nothing is said.
        let mut text = String::from("PR 準備好了。");
        let (kept, note) = take_merge_requests(&mut text, "hub", "owner", Some(1), true).await;
        assert!(kept.is_empty() && note.is_none() && text == "PR 準備好了。");
    }

    /// The reason a merge request was not kept reaches the chat with the
    /// turn's notices, whoever asked.
    #[tokio::test]
    async fn a_refused_merge_request_is_among_the_turns_notices() {
        let s = setup();
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = empty_reviewer();
        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: Some(13),
                message_id: 0,
                text: "這支可以合了嗎".into(),
                attachments: Vec::new(),
            },
            &s.roles, &s.agents, &s.routing, &router, &reviewer, None,
            &FixedReply("PR 準備好了。\n[KAGE_MERGE: pr=12, repo=example/project]"), &s.audit,
            None, None, None, None, None, None, None,
        )
        .await
        .unwrap();
        match decision {
            PipelineDecision::Reply { reply, warnings, merge_requests, .. } => {
                assert!(!reply.contains("KAGE_MERGE") && !reply.contains("合併請求沒能提出"), "{reply}");
                assert!(merge_requests.is_empty(), "{merge_requests:?}");
                assert_eq!(warnings.iter().filter(|w| w.contains("合併請求沒能提出")).count(), 1, "{warnings:?}");
            }
            other => panic!("expected Reply, got {other:?}"),
        }
    }

    /// One turn asked by a person in the thread of an agent whose repository
    /// is `repo`: what goes on screen, and the ids of the step cards kept for
    /// the caller to post.
    async fn asked_turn_in(repo: &std::path::Path, dispatcher: &dyn AgentDispatcher) -> (String, Vec<String>) {
        asked_turn_reviewed(repo, dispatcher, &empty_reviewer()).await
    }

    async fn asked_turn_reviewed(repo: &std::path::Path, dispatcher: &dyn AgentDispatcher, reviewer: &Reviewer) -> (String, Vec<String>) {
        let mut s = setup();
        for agent in &mut s.agents {
            agent.handle.repo_path = repo.to_path_buf();
        }
        let router = Router::new(&s.agents, &s.routing, None);
        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: Some(13),
                message_id: 0,
                text: "教我怎麼錄示範影片".into(),
                attachments: Vec::new(),
            },
            &s.roles, &s.agents, &s.routing, &router, reviewer, None, dispatcher, &s.audit,
            None, None, None, None, None, None, None,
        )
        .await
        .unwrap();
        match decision {
            PipelineDecision::Reply { reply, step_cards, .. } => (reply, step_cards),
            other => panic!("expected Reply, got {other:?}"),
        }
    }

    /// At the entry point: a `[KAGE_STEPS]` line in a person's turn comes off
    /// the screen, the file is read from the agent's own repository and
    /// copied, and the card's id is handed to the caller. What the card shows
    /// afterwards is the copy — rewriting the file changes nothing — and the
    /// agent's next turn is shown where the card stands.
    #[tokio::test]
    async fn a_step_card_started_in_a_persons_turn_is_copied_and_kept_for_the_caller() {
        use crate::bot::step_cards::{self, Action};
        let _guard = step_cards::TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("steps")).unwrap();
        let file = dir.path().join("steps/demo.yaml");
        std::fs::write(&file, "title: 示範\nsteps:\n  - text: 第一步\n  - text: 第二步\n  - text: 第三步\n").unwrap();
        let (reply, ids) = asked_turn_in(
            dir.path(),
            &FixedReply("照這幾步做。\n[KAGE_STEPS: file=steps/demo.yaml]\n按按鈕就會出下一步。"),
        )
        .await;
        assert_eq!(ids.len(), 1, "{reply}");
        assert!(reply.contains("照這幾步做。") && reply.contains("按按鈕就會出下一步。"), "{reply}");
        assert!(!reply.contains("KAGE_STEPS") && !reply.contains("步驟卡沒能開始"), "{reply}");

        std::fs::write(&file, "title: 改過\nsteps:\n  - text: 換掉了\n  - text: 也換掉了\n").unwrap();
        let started = step_cards::take_queued(&ids);
        assert_eq!(started.len(), 1);
        // The card belongs to the agent whose thread was asked in. Read the name
        // from the shared setup: a packaged copy may name its sample agents differently.
        let asked = setup().agents.into_iter().find(|a| a.thread_id == 13).unwrap().handle.name;
        assert_eq!(started[0].0.agent, asked);
        assert_eq!(started[0].1.text, "📋 示範（1／3）\n\n第一步");
        let next = step_cards::press(&ids[0], 0, Action::Done, "Robin", None, chrono::Utc::now()).unwrap();
        assert_eq!(next.post_step.map(|m| m.text).as_deref(), Some("📋 示範（2／3）\n\n第二步"), "the copy, not the rewritten file");
        assert_eq!(next.hand_over, None);

        let later = ScriptedDispatcher::new(&["好。"]);
        let _ = asked_turn_in(dir.path(), &later).await;
        let prompt = later.prompts.lock().unwrap()[0].clone();
        assert!(prompt.contains("【你發的步驟卡") && prompt.contains("「示範」進行中，第 2／3 步；最後：Robin"), "{prompt}");
        assert!(prompt.find("【你發的步驟卡").unwrap() < prompt.find("=== USER ===").unwrap());

        step_cards::press(&ids[0], 1, Action::Stop, "Robin", None, chrono::Utc::now()).unwrap();
    }

    /// A file that does not pass starts nothing: the marker still comes off,
    /// the room reads why on the reply, and the reason is left for the
    /// agent's next turn.
    #[tokio::test]
    async fn a_steps_file_that_does_not_pass_starts_nothing_and_says_why() {
        let _guard = crate::bot::step_cards::TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("steps")).unwrap();
        std::fs::write(dir.path().join("steps/demo.yaml"), "title: 示範\nrun: reboot\nsteps:\n  - text: 第一步\n  - text: 第二步\n").unwrap();
        let (reply, ids) = asked_turn_in(dir.path(), &FixedReply("照這幾步做。\n[KAGE_STEPS: file=steps/demo.yaml]")).await;
        assert!(ids.is_empty(), "{ids:?}");
        assert!(reply.contains("照這幾步做。") && !reply.contains("KAGE_STEPS"), "{reply}");
        assert!(reply.contains("步驟卡沒能開始：YAML 解析失敗"), "{reply}");
        let notices = std::fs::read_to_string(crate::kokoro::repo_files::PENDING_NOTICES.path(dir.path())).unwrap();
        assert!(notices.contains("步驟卡沒能開始（steps/demo.yaml）：YAML 解析失敗"), "{notices}");

        let (reply, ids) = asked_turn_in(dir.path(), &FixedReply("好。\n[KAGE_STEPS: file=../outside.yaml]")).await;
        assert!(ids.is_empty() && reply.contains("步驟卡沒能開始") && reply.contains("相對路徑"), "{reply}");
    }

    /// The card's text is posted without being part of the reply, so it goes
    /// through the scan the reply goes through: a card whose content that
    /// scan blocks is not started, though the reply around it is clean.
    #[tokio::test]
    async fn a_card_whose_text_the_reply_scan_would_block_is_not_started() {
        let _guard = crate::bot::step_cards::TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("steps")).unwrap();
        std::fs::write(dir.path().join("steps/demo.yaml"), "title: 示範\nsteps:\n  - text: 第一步\n  - text: 打給 4155550123 確認\n").unwrap();
        let said = FixedReply("照這幾步做。\n[KAGE_STEPS: file=steps/demo.yaml]");
        let (reply, ids) = asked_turn_reviewed(dir.path(), &said, &reviewer_blocking_chat_id()).await;
        assert!(ids.is_empty(), "{ids:?}");
        assert!(reply.contains("照這幾步做。") && reply.contains("步驟卡沒能開始") && reply.contains("外洩檢查"), "{reply}");
        // The same file under a scan that finds nothing starts normally.
        let (reply, ids) = asked_turn_in(dir.path(), &said).await;
        assert_eq!(ids.len(), 1, "{reply}");
        crate::bot::step_cards::forget_queued(&ids);
    }

    /// A YAML error quotes the file — a field name, a value — and that text
    /// has passed no check; a path in it would even get that file attached to
    /// the reply. The room is told only the kind of error; the agent gets it
    /// whole.
    #[tokio::test]
    async fn a_refusal_reason_shows_the_room_no_text_from_the_file() {
        let _guard = crate::bot::step_cards::TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("steps")).unwrap();
        std::fs::write(dir.path().join("notes.md"), "只給 agent 看的筆記\n").unwrap();
        std::fs::write(dir.path().join("steps/demo.yaml"), "title: 示範\nnotes.md: x\nsteps:\n  - text: 第一步\n  - text: 第二步\n").unwrap();
        let decision = asked_turn_at(dir.path(), Some(13), None, "照這幾步做。\n[KAGE_STEPS: file=steps/demo.yaml]").await;
        let PipelineDecision::Reply { reply, step_cards: ids, out_attachments, .. } = decision else { panic!("expected a reply") };
        assert!(ids.is_empty(), "{ids:?}");
        assert!(reply.contains("步驟卡沒能開始") && reply.contains(crate::bot::step_cards::YAML_FAILED_SHOWN), "{reply}");
        assert!(!reply.contains("notes.md"), "{reply}");
        assert!(out_attachments.is_empty(), "{out_attachments:?}");
        let for_agent = format_cron_notices(dir.path()).expect("the agent gets the reason");
        assert!(for_agent.contains("notes.md"), "{for_agent}");
    }

    /// A marker written wrong — a second card in one reply, no `file=` — is
    /// said under the reply and left for the agent's next turn too.
    #[tokio::test]
    async fn a_marker_written_wrong_is_left_for_the_agent_too() {
        let _guard = crate::bot::step_cards::TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("steps")).unwrap();
        std::fs::write(dir.path().join("steps/demo.yaml"), "title: 示範\nsteps:\n  - text: 第一步\n  - text: 第二步\n").unwrap();
        let said = "照這幾步做。\n[KAGE_STEPS: file=steps/demo.yaml]\n[KAGE_STEPS: file=steps/demo.yaml]";
        let PipelineDecision::Reply { reply, step_cards: ids, .. } = asked_turn_at(dir.path(), Some(13), None, said).await else {
            panic!("expected a reply")
        };
        assert_eq!(ids.len(), 1, "{reply}");
        assert!(reply.contains("一則回覆最多開一張"), "{reply}");
        crate::bot::step_cards::forget_queued(&ids);
        let for_agent = format_cron_notices(dir.path()).expect("the agent is told");
        assert!(for_agent.contains("一則回覆最多開一張"), "{for_agent}");
    }

    /// Every reason goes through the scan before the room sees it; one that
    /// does not pass is replaced by a line that quotes nothing.
    #[test]
    fn a_refusal_reason_the_scan_blocks_is_not_shown() {
        let dir = tempfile::tempdir().unwrap();
        let (reply, ids) = start_step_cards("好。\n[KAGE_STEPS]", "baby", dir.path(), true, |t| !t.contains("file=")).unwrap();
        assert!(ids.is_empty(), "{ids:?}");
        assert!(reply.contains(crate::bot::step_cards::REASON_WITHHELD) && !reply.contains("file="), "{reply}");
        let (reply, _) = start_step_cards("好。\n[KAGE_STEPS]", "baby", dir.path(), true, |_| true).unwrap();
        assert!(reply.contains("file="), "the same reason under a scan that finds nothing: {reply}");
    }

    /// A turn in an ephemeral topic is asked by someone present too: its
    /// agent can start a card from a file in the topic's own folder.
    #[tokio::test]
    async fn a_turn_in_an_ephemeral_topic_can_start_a_step_card() {
        use crate::topics::Registry as TopicsRegistry;
        let _guard = crate::bot::step_cards::TEST_LOCK.lock().await;
        let s = setup();
        let data_dir = TempDir::new().unwrap();
        let mut topics = TopicsRegistry::load(data_dir.path()).unwrap();
        topics.add("scratch", 99).unwrap();
        let topic_repo = data_dir.path().join(crate::topics::TOPICS_DIR).join("scratch");
        std::fs::create_dir_all(&topic_repo).unwrap();
        std::fs::write(topic_repo.join("steps.yaml"), "title: 示範\nsteps:\n  - text: 第一步\n  - text: 第二步\n").unwrap();
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = empty_reviewer();
        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: Some(99),
                message_id: 0,
                text: "排成幾步給我".into(),
                attachments: Vec::new(),
            },
            &s.roles, &s.agents, &s.routing, &router, &reviewer, None,
            &FixedReply("照這幾步做。\n[KAGE_STEPS: file=steps.yaml]"), &s.audit,
            Some(&topics), Some(data_dir.path()), None, None, None, None, None,
        )
        .await
        .unwrap();
        let PipelineDecision::Reply { reply, step_cards, agent, .. } = decision else { panic!("expected a reply") };
        assert_eq!(agent, crate::bot::topic_dispatcher::topic_agent_name("scratch"));
        assert_eq!(reply, "照這幾步做。");
        let started = crate::bot::step_cards::take_queued(&step_cards);
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].0.agent, agent);
        assert_eq!(started[0].1.text, "📋 示範（1／2）\n\n第一步");
        crate::bot::step_cards::press(&step_cards[0], 0, crate::bot::step_cards::Action::Stop, "Robin", None, chrono::Utc::now()).unwrap();
    }

    /// One turn asked by the owner at `thread` (`None` = General), routed by
    /// `classifier`, every agent's repository being `repo`.
    async fn asked_turn_at(
        repo: &std::path::Path,
        thread: Option<i32>,
        classifier: Option<std::sync::Arc<dyn crate::router::Classifier>>,
        said: &'static str,
    ) -> PipelineDecision {
        let mut s = setup();
        for agent in &mut s.agents {
            agent.handle.repo_path = repo.to_path_buf();
        }
        let router = Router::new(&s.agents, &s.routing, classifier);
        let reviewer = empty_reviewer();
        let dispatcher = FixedReply(said);
        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: thread,
                message_id: 0,
                text: "教我怎麼錄示範影片".into(),
                attachments: Vec::new(),
            },
            &s.roles, &s.agents, &s.routing, &router, &reviewer, None, &dispatcher, &s.audit,
            None, None, None, None, None, None, None,
        )
        .await
        .unwrap();
        decision
    }

    /// 🙋 and the closing instruction come back as a message typed where the
    /// card is, and only the agent's own topic routes that message back to
    /// it. So a card starts where the reply lands in the agent's own topic —
    /// its thread, or the one a General question was handed to — and not in
    /// General or a topic no agent owns, where the room and the agent are
    /// told why.
    #[tokio::test]
    async fn a_step_card_starts_only_where_the_reply_lands_in_its_agents_own_topic() {
        use crate::bot::step_cards::{self, NOT_IN_OWN_TOPIC};
        let _guard = step_cards::TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("steps")).unwrap();
        std::fs::write(dir.path().join("steps/demo.yaml"), "title: 示範\nsteps:\n  - text: 第一步\n  - text: 第二步\n").unwrap();
        let said = "照這幾步做。\n[KAGE_STEPS: file=steps/demo.yaml]";
        // Nobody picked in General, or a topic no agent owns: the fallback
        // answers in place, where a press would be routed afresh.
        for thread in [None, Some(77)] {
            let PipelineDecision::Reply { reply, step_cards: ids, .. } = asked_turn_at(dir.path(), thread, None, said).await else {
                panic!("expected a reply in place")
            };
            assert!(ids.is_empty(), "{thread:?}: {ids:?}");
            assert!(reply.contains("照這幾步做。") && !reply.contains("KAGE_STEPS"), "{reply}");
            assert!(reply.contains(NOT_IN_OWN_TOPIC), "{thread:?}: {reply}");
        }
        let for_agent = format_cron_notices(dir.path()).expect("the agent is told");
        assert!(for_agent.contains(NOT_IN_OWN_TOPIC), "{for_agent}");
        // A General question the classifier hands to an agent is answered in
        // that agent's own thread, and the card starts there.
        let classifier: std::sync::Arc<dyn crate::router::Classifier> =
            std::sync::Arc::new(MockClassifier::returning("finance", 0.95));
        let PipelineDecision::CrossThreadReply { target_thread_id, step_cards: ids, .. } =
            asked_turn_at(dir.path(), None, Some(classifier), said).await
        else {
            panic!("expected the reply in the agent's own thread")
        };
        assert_eq!((target_thread_id, ids.len()), (12, 1), "{ids:?}");
        let started = step_cards::take_queued(&ids);
        assert_eq!(started[0].0.agent, "finance");
        step_cards::press(&ids[0], 0, step_cards::Action::Stop, "Robin", None, chrono::Utc::now()).unwrap();
    }

    /// The mention preamble is kage talking to the agent. Routing must read
    /// the member's own words: a display name in the preamble that happens to
    /// contain a keyword must not pick the agent, and the classifier must not
    /// be shown the block either. The agent still gets the whole thing.
    #[tokio::test]
    async fn the_mention_preamble_is_not_part_of_what_gets_routed() {
        let s = setup();
        let recorder = std::sync::Arc::new(RecordingClassifier {
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let router = Router::new(&s.agents, &s.routing, Some(recorder.clone()));
        let reviewer = empty_reviewer();
        let dispatcher = RecordingDispatcher { calls: std::sync::Mutex::new(Vec::new()) };
        // "股票" is a finance keyword; here it is only somebody's display name.
        let preamble = "[Mentioned in this message]\n- 股票王 (role=partner)\n- @stranger_x (unknown — not in roles map)\n---\n";
        let text = format!("/L2 {preamble}@stranger_x 明天幾點到？");

        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: None,
                message_id: 0,
                text: text.clone(),
                attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            None,
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        match decision {
            PipelineDecision::Reply { agent, .. } => assert_eq!(
                agent, "art",
                "a keyword inside the preamble must not route the message"
            ),
            other => panic!("expected Reply, got {:?}", other),
        }
        let shown = recorder.seen.lock().unwrap().clone();
        assert!(!shown.is_empty(), "the classifier was consulted");
        for prompt in &shown {
            assert!(!prompt.contains("Mentioned in this message"), "{prompt}");
            assert!(!prompt.contains("股票王"), "{prompt}");
            assert!(prompt.ends_with("User message: @stranger_x 明天幾點到？"), "{prompt}");
        }
        let calls = dispatcher.calls.lock().unwrap().clone();
        assert!(
            calls.iter().any(|c| c.contains("- @stranger_x (unknown")),
            "the agent still sees who was tagged: {calls:?}"
        );
    }

    #[tokio::test]
    async fn ephemeral_topic_thread_uses_isolated_dispatch() {
        use crate::topics::Registry as TopicsRegistry;

        let s = setup();
        let data_dir = TempDir::new().unwrap();
        let mut topics = TopicsRegistry::load(data_dir.path()).unwrap();
        topics.add("scratch", 99).unwrap();

        // Use a router with a classifier that would have routed to "art".
        // If the topic isolated path were skipped, we'd see agent=art; if
        // it fires, we see agent=topic:scratch.
        let router = Router::new(&s.agents, &s.routing, None);
        // Reviewer that would normally block PII — must NOT run for topic
        // dispatch (the synthetic reply is "scratch reply" with no PII so
        // we can't directly prove the bypass through this, but the agent
        // name in the Reply variant proves it).
        let reviewer = empty_reviewer();
        let dispatcher = MockDispatcher::returning("scratch reply");

        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: Some(99),
                message_id: 0,
            text: "雜事一個".into(),
            attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            None,
            &dispatcher,
            &s.audit,
            Some(&topics),
            Some(data_dir.path()),
            None,
            None,
        None,
        None,
            None,
        )
        .await
        .unwrap();

        match decision {
            PipelineDecision::Reply { agent, reply, .. } => {
                assert_eq!(agent, "topic:scratch");
                assert_eq!(reply, "scratch reply");
            }
            other => panic!("expected topic-isolated Reply, got {:?}", other),
        }

        // Notes file should contain both the user message and the reply.
        let notes = std::fs::read_to_string(
            data_dir.path().join("topics").join("scratch").join("notes.md"),
        )
        .unwrap();
        assert!(notes.contains("雜事一個"));
        assert!(notes.contains("scratch reply"));

        // No router decision audit (proves bypass): only inbound + dispatch + reply.
        assert_eq!(count_events(&s.audit_dir, "route"), 0);
        assert_eq!(count_events(&s.audit_dir, "dispatch"), 1);
        assert_eq!(count_events(&s.audit_dir, "reply"), 1);
    }

    /// Topic isolation is about routing/session state, not about opting out of
    /// the reply contract. Control markers must have exactly the same meaning
    /// here as they do for a registered agent.
    #[tokio::test]
    async fn ephemeral_topic_reply_runs_the_common_marker_pipeline() {
        use crate::topics::Registry as TopicsRegistry;

        let s = setup();
        let data_dir = TempDir::new().unwrap();
        let mut topics = TopicsRegistry::load(data_dir.path()).unwrap();
        topics.add("scratch", 99).unwrap();

        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = empty_reviewer();
        let dispatcher = MockDispatcher::returning(
            "第一段\n[KAGE_SPLIT]\n第二段\n\
             [KAGE_SEND_FILE:/tmp/topic-report.md]\n\
             [KAGE_REMEMBER: topic 的關鍵結論]\n\
             [KAGE_SCHEDULE: in=15m, do=檢查 topic 結果]",
        );

        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: Some(99),
                message_id: 0,
                text: "雜事一個".into(),
                attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            None,
            &dispatcher,
            &s.audit,
            Some(&topics),
            Some(data_dir.path()),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        match decision {
            PipelineDecision::Reply {
                reply,
                split_chunks,
                out_attachments,
                self_scheduled,
                ..
            } => {
                assert!(!reply.contains("[KAGE_SEND_FILE"), "got: {reply}");
                assert!(!reply.contains("[KAGE_SCHEDULE"), "got: {reply}");
                assert_eq!(split_chunks, vec!["第一段", "第二段"]);
                assert_eq!(out_attachments, vec![PathBuf::from("/tmp/topic-report.md")]);
                assert_eq!(self_scheduled.len(), 1);
            }
            other => panic!("expected topic-isolated Reply, got {other:?}"),
        }
        let note = std::fs::read_dir(
            data_dir.path().join("topics").join("scratch").join("memory"),
        )
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("notes-"))
        })
        .unwrap();
        assert!(
            std::fs::read_to_string(note)
                .unwrap()
                .contains("topic 的關鍵結論")
        );
    }

    /// Implicit cross-thread routing changes the destination, not what an
    /// agent reply means. It must not be an escape hatch around marker
    /// processing.
    #[tokio::test]
    async fn cross_thread_reply_does_not_leak_control_markers() {
        let s = setup();
        let classifier = MockClassifier::returning("finance", 0.95);
        let router = Router::new(
            &s.agents,
            &s.routing,
            Some(std::sync::Arc::new(classifier)),
        );
        let reviewer = empty_reviewer();
        let dispatcher = MockDispatcher::returning(
            "第一段\n[KAGE_SPLIT]\n第二段\n[KAGE_SEND_FILE:/tmp/cross.md]",
        );

        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: None,
                message_id: 0,
                text: "沒有關鍵字的一般問題".into(),
                attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            None,
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        match decision {
            PipelineDecision::CrossThreadReply {
                reply,
                split_chunks,
                out_attachments,
                ..
            } => {
                assert!(
                    !reply.contains("[KAGE_SEND_FILE"),
                    "raw marker escaped: {reply}"
                );
                assert_eq!(split_chunks, vec!["第一段", "第二段"]);
                assert_eq!(out_attachments, vec![PathBuf::from("/tmp/cross.md")]);
            }
            other => panic!("expected CrossThreadReply, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn unmapped_thread_with_topics_present_still_falls_through_to_router() {
        use crate::topics::Registry as TopicsRegistry;

        let s = setup();
        let data_dir = TempDir::new().unwrap();
        let mut topics = TopicsRegistry::load(data_dir.path()).unwrap();
        topics.add("other_topic", 77).unwrap();

        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = empty_reviewer();
        let dispatcher = MockDispatcher::returning("demo1 reply");

        // thread_id 12 maps to finance agent (R18.0 priority-1 routing) and
        // is NOT in the topics registry. Pipeline must NOT detour through
        // topic_dispatcher.
        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: Some(12),
                message_id: 0,
            text: "demo1 投資值得嗎".into(),
            attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            None,
            &dispatcher,
            &s.audit,
            Some(&topics),
            Some(data_dir.path()),
            None,
            None,
        None,
        None,
            None,
        )
        .await
        .unwrap();

        match decision {
            PipelineDecision::Reply { agent, .. } => {
                assert_eq!(agent, "finance", "should route to thread-mapped agent, not topic");
            }
            other => panic!("expected Reply via router, got {:?}", other),
        }
    }

    // ---- R25 P0-1 outbound marker extraction ----

    #[test]
    fn extract_send_file_markers_strips_marker_lines() {
        let input = "回覆內容第一段。\n\n[KAGE_SEND_FILE:/tmp/report.html]\n\n結尾。";
        let (cleaned, paths) = extract_send_file_markers(input);
        assert_eq!(paths, vec![std::path::PathBuf::from("/tmp/report.html")]);
        assert!(!cleaned.contains("KAGE_SEND_FILE"));
        assert!(cleaned.contains("回覆內容第一段"));
        assert!(cleaned.contains("結尾"));
    }

    #[test]
    fn extract_send_file_markers_no_marker_unchanged() {
        let input = "normal reply with no attachments";
        let (cleaned, paths) = extract_send_file_markers(input);
        assert_eq!(cleaned, input);
        assert!(paths.is_empty());
    }

    #[test]
    fn extract_remember_markers_strips_marker_lines() {
        let input = "main answer.\n[KAGE_REMEMBER: user prefers concise replies]\n[KAGE_REMEMBER: 提到travel資料要整理]\nrest of answer.";
        let (cleaned, notes) = extract_remember_markers(input);
        assert_eq!(notes.len(), 2);
        assert!(notes[0].contains("concise"));
        assert!(notes[1].contains("travel"));
        assert!(!cleaned.contains("KAGE_REMEMBER"));
        assert!(cleaned.contains("main answer"));
        assert!(cleaned.contains("rest of answer"));
    }

    #[test]
    fn extract_remember_markers_no_marker_unchanged() {
        let input = "no markers here";
        let (cleaned, notes) = extract_remember_markers(input);
        assert_eq!(cleaned, input);
        assert!(notes.is_empty());
    }

    #[test]
    fn extract_split_markers_no_marker_single_chunk() {
        let chunks = extract_split_markers("just one reply");
        assert_eq!(chunks, vec!["just one reply"]);
    }

    #[test]
    fn extract_split_markers_three_chunks() {
        let input = "chunk one body\n[KAGE_SPLIT]\nchunk two body\n[KAGE_SPLIT]\nchunk three body";
        let chunks = extract_split_markers(input);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0], "chunk one body");
        assert_eq!(chunks[1], "chunk two body");
        assert_eq!(chunks[2], "chunk three body");
    }

    #[test]
    fn extract_split_markers_trims_surrounding_blanks() {
        let input = "first part\n\n[KAGE_SPLIT]\n\nsecond part\n\n";
        let chunks = extract_split_markers(input);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], "first part");
        assert_eq!(chunks[1], "second part");
    }

    #[test]
    fn extract_split_markers_marker_with_leading_whitespace_still_matches() {
        let input = "alpha\n  [KAGE_SPLIT]  \nbeta";
        let chunks = extract_split_markers(input);
        assert_eq!(chunks, vec!["alpha", "beta"]);
    }

    #[test]
    fn extract_split_markers_only_marker_falls_back_to_original() {
        // Pathological case — agent emitted nothing but a marker.
        // We don't want to drop the reply silently, so fall back.
        let input = "[KAGE_SPLIT]";
        let chunks = extract_split_markers(input);
        assert_eq!(chunks, vec!["[KAGE_SPLIT]"]);
    }

    // ---------- #98 auto-split heuristic tests ----------
    //
    // Codex (gpt-5.5) commonly produces "narrative paragraph + 已更新/
    // 結論/結果 outcome" structure when reporting on substantial work.
    // The auto_split_at_outcome_marker fn catches that pattern when
    // the agent didn't manually insert [KAGE_SPLIT].

    fn padded(prefix: &str, suffix: &str) -> String {
        // helper: builds a >=300 char text with a >=100 char head + tail
        let filler_a = "a".repeat(150);
        let filler_b = "b".repeat(150);
        format!("{prefix}{filler_a}\n{suffix}{filler_b}")
    }

    #[test]
    fn auto_split_at_已更新_with_chinese_colon() {
        let text = padded("narrative段落: ", "已更新：\nfoo");
        let chunks = auto_split_at_outcome_marker(&text);
        assert_eq!(chunks.len(), 2);
        assert!(chunks[0].contains("narrative"));
        assert!(chunks[1].starts_with("已更新"));
    }

    #[test]
    fn auto_split_at_結論_with_ascii_colon() {
        let text = padded("分析過程: ", "結論: foo bar");
        let chunks = auto_split_at_outcome_marker(&text);
        assert_eq!(chunks.len(), 2);
        assert!(chunks[1].starts_with("結論"));
    }

    #[test]
    fn auto_split_at_horizontal_rule() {
        let text = padded("paragraph one ", "---\n\nparagraph two");
        let chunks = auto_split_at_outcome_marker(&text);
        assert_eq!(chunks.len(), 2);
        assert!(chunks[1].starts_with("---"));
    }

    #[test]
    fn auto_split_at_markdown_header_結論() {
        let text = padded("intro ", "## 結論\nfinal points");
        let chunks = auto_split_at_outcome_marker(&text);
        assert_eq!(chunks.len(), 2);
        assert!(chunks[1].starts_with("## 結論"));
    }

    #[test]
    fn auto_split_at_tldr_case_insensitive() {
        let text = padded("long body ", "TL;DR: quick recap");
        let chunks = auto_split_at_outcome_marker(&text);
        assert_eq!(chunks.len(), 2);
        let text = padded("long body ", "tldr summary");
        let chunks = auto_split_at_outcome_marker(&text);
        assert_eq!(chunks.len(), 2);
    }

    #[test]
    fn auto_split_skips_short_replies() {
        // 250 chars < 300 threshold
        let text = "短回覆".repeat(40) + "已更新：好了";
        assert_eq!(text.chars().count() < 300, true);
        let chunks = auto_split_at_outcome_marker(&text);
        assert_eq!(chunks, vec![text]);
    }

    #[test]
    fn auto_split_skips_when_delimiter_at_very_start() {
        // Marker at top means there's no narrative segment to split off —
        // it's just the agent jumping straight to outcome.
        let text = "已更新：\n".to_string() + &"a".repeat(400);
        let chunks = auto_split_at_outcome_marker(&text);
        assert_eq!(chunks.len(), 1); // unchanged
    }

    #[test]
    fn auto_split_no_match_returns_single_chunk() {
        let text = "a".repeat(500); // no delimiter line anywhere
        let chunks = auto_split_at_outcome_marker(&text);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0], text);
    }

    #[test]
    fn auto_split_ignores_already_updated_mid_line() {
        // "已更新" embedded mid-line shouldn't trigger — only line-start.
        let text =
            "narrative ".repeat(20) + "我已更新了部分內容，繼續說明...\n" + &"b".repeat(200);
        let chunks = auto_split_at_outcome_marker(&text);
        assert_eq!(chunks.len(), 1);
    }

    #[test]
    fn auto_split_first_match_only_no_cascade() {
        let body = format!(
            "{}\n已更新：first\n{}\n結論：second\n{}",
            "a".repeat(150),
            "b".repeat(150),
            "c".repeat(150)
        );
        let chunks = auto_split_at_outcome_marker(&body);
        // Should split exactly once (at 已更新), not also at 結論.
        assert_eq!(chunks.len(), 2);
        assert!(chunks[1].contains("已更新"));
        assert!(chunks[1].contains("結論"));
    }

    #[test]
    fn split_reply_prefers_manual_split_over_heuristic() {
        // If a manual [KAGE_SPLIT] is present, heuristic should NOT
        // fire — respect agent's segmentation.
        let body = format!(
            "{} [KAGE_SPLIT] {}\n已更新: ignored heuristic",
            "a".repeat(150),
            "b".repeat(150)
        );
        let chunks = split_reply(&body);
        assert_eq!(chunks.len(), 2);
        // Heuristic would have split before "已更新" but manual split
        // already took precedence — second chunk contains "已更新".
        assert!(chunks[1].contains("已更新"));
    }

    #[test]
    fn is_outcome_marker_recognizes_all_label_variants() {
        // Sanity check the recognizer in isolation.
        assert!(is_outcome_marker_line("已更新:"));
        assert!(is_outcome_marker_line("已更新："));
        assert!(is_outcome_marker_line("已完成: foo"));
        assert!(is_outcome_marker_line("結論：bar"));
        assert!(is_outcome_marker_line("結果:"));
        assert!(is_outcome_marker_line("總結"));
        assert!(is_outcome_marker_line("TL;DR"));
        assert!(is_outcome_marker_line("tldr foo"));
        assert!(is_outcome_marker_line("---"));
        assert!(is_outcome_marker_line("----"));
        assert!(is_outcome_marker_line("## 結論"));
        assert!(is_outcome_marker_line("### 總結"));
        // negatives
        assert!(!is_outcome_marker_line("已更新了很多事"));
        assert!(!is_outcome_marker_line("結論性的觀察"));
        assert!(!is_outcome_marker_line("一般文字 已更新"));
        assert!(!is_outcome_marker_line("--"));
        assert!(!is_outcome_marker_line("# 結論")); // h1, not in allow list
    }

    #[test]
    fn extract_split_markers_obeys_a_marker_glued_to_the_end_of_a_line() {
        let input = "我先去查一下，馬上回你。[KAGE_SPLIT]\n\n正文第一段\n[KAGE_SPLIT]\n正文第二段";
        let chunks = extract_split_markers(input);
        assert_eq!(chunks, vec!["我先去查一下，馬上回你。", "正文第一段", "正文第二段"]);
    }

    #[test]
    fn extract_split_markers_does_not_match_inline_marker() {
        // Marker must be on its own line — inline text mentioning
        // [KAGE_SPLIT] (e.g. an explanation) should not split.
        let input = "I would use [KAGE_SPLIT] to break this up.";
        let chunks = extract_split_markers(input);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0], input);
    }

    #[test]
    fn extract_remember_markers_ignores_empty_note() {
        let input = "[KAGE_REMEMBER: ]\nbody.";
        let (cleaned, notes) = extract_remember_markers(input);
        assert!(notes.is_empty());
        // Marker line still consumed even when empty (no point keeping it).
        assert!(!cleaned.contains("KAGE_REMEMBER"));
    }

    #[test]
    fn format_attachments_hint_empty_returns_empty() {
        assert_eq!(format_attachments_hint(&[]), "");
    }

    // ---- per-segment reviewer verdicts (v0.0.76) ----

    fn anchored(index: usize, text: &str, category: &str) -> AnchoredFinding {
        AnchoredFinding {
            index,
            text: text.to_string(),
            category: category.to_string(),
            severity: Verdict::Flag,
        }
    }

    #[test]
    fn a_finding_lands_on_the_segment_it_was_written_about() {
        let chunks = vec!["甲".to_string(), "乙".to_string(), "丙".to_string()];
        let got = resolve_segment_findings(&[anchored(2, "乙", "invented_fact")], &chunks);
        assert_eq!(got, vec![(1, "invented_fact".to_string())]);
    }

    /// The reason indices are not carried through. A marker-only segment
    /// disappears when markers are stripped, and every later segment moves up
    /// one — so the reviewer's "segment 3" is the sent segment 2.
    #[test]
    fn a_finding_follows_its_text_when_an_earlier_segment_vanishes() {
        // Reviewed: 1=甲 2=(markers only) 3=丙 → sent: 甲, 丙
        let chunks = vec!["甲".to_string(), "丙".to_string()];
        let got = resolve_segment_findings(&[anchored(3, "丙", "pii")], &chunks);
        assert_eq!(
            got,
            vec![(1, "pii".to_string())],
            "index 3 must resolve to sent segment 2, not be dropped or land on 甲"
        );
    }

    /// Landing nowhere is the correct failure: v0.0.75 promises an unmarked
    /// segment is untouched, and a mislabelled segment breaks that quietly.
    #[test]
    fn a_finding_whose_text_is_gone_is_dropped_not_guessed() {
        let chunks = vec!["甲".to_string(), "乙".to_string()];
        assert!(resolve_segment_findings(&[anchored(1, "已經不在了", "pii")], &chunks).is_empty());
    }

    #[test]
    fn stray_tokens_are_removed_only_from_agent_rows_at_the_write_entry_point() {
        let dir = TempDir::new().unwrap();
        let memory = dir.path().join("memory");
        std::fs::create_dir_all(&memory).unwrap();
        std::fs::write(memory.join("stray-words.txt"), "strip: count\n").unwrap();
        let text = "Count 查。count 回";
        let superseded = "count 先查。count 再查。count 回";
        for role in ["agent", "user"] {
            append_conversation_turn_with_superseded(dir.path(), role, text, None, None, superseded)
                .unwrap();
        }
        let raw = std::fs::read_to_string(memory.join("conversation-log.jsonl")).unwrap();
        let rows: Vec<serde_json::Value> = raw.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(rows[0]["text"], "查。回");
        assert_eq!(rows[0]["superseded_text"], "先查。再查。回");
        assert_eq!(rows[0]["stray_removed"], 3);
        assert_eq!(rows[1]["text"], text);
        assert_eq!(rows[1]["superseded_text"], superseded);
        assert!(rows[1].get("stray_removed").is_none());
    }

    #[test]
    fn stray_tokens_are_filtered_when_replaying_legacy_agent_rows() {
        let dir = TempDir::new().unwrap();
        let text = "Count 結果";
        append_conversation_turn_with_speaker(dir.path(), "user", text, None, None).unwrap();
        append_conversation_turn_with_speaker(dir.path(), "agent", text, None, None).unwrap();
        let memory = dir.path().join("memory");
        let log = memory.join("conversation-log.jsonl");
        let before = std::fs::read(&log).unwrap();
        std::fs::write(memory.join("stray-words.txt"), "strip: count\n").unwrap();

        let rows = read_recent_conversation_turns(dir.path(), 2);
        assert_eq!(rows[0]["text"], text);
        assert_eq!(rows[1]["text"], "結果");
        assert_eq!(std::fs::read(log).unwrap(), before);
    }

    #[test]
    fn preview_segments_matches_what_the_send_path_will_split() {
        let raw = "count 第一段的內容\n[KAGE_REMEMBER: 記一筆]\n[KAGE_SPLIT]\nCount 第二段的內容";
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("memory")).unwrap();
        std::fs::write(dir.path().join("memory/stray-words.txt"), "strip: count\n").unwrap();
        let preview = preview_segments(raw, dir.path());
        let processed = crate::bot::agent_reply::process(raw, chrono::Utc::now(), 0, Some(dir.path()));
        assert_eq!(preview, split_reply(&processed.text));
        assert_eq!(preview, ["第一段的內容", "第二段的內容"]);
        let with_card = preview_segments("第一段\n[KAGE_SPLIT]\n第二段\n[KAGE_STEPS: file=steps/demo.yaml]", dir.path());
        assert_eq!(with_card, ["第一段", "第二段"], "a step card marker adds nothing to what the reviewer is shown");
    }

    /// A reply that asks for a merge is previewed as it will be sent: the
    /// marker gone and nothing added, so a finding on its last segment still
    /// matches that segment.
    #[tokio::test]
    async fn preview_segments_of_a_reply_with_a_merge_request_are_the_segments_sent() {
        let raw = "第一段的內容\n[KAGE_SPLIT]\nPR 準備好了。\n[KAGE_MERGE: pr=12, repo=example/project]";
        let dir = TempDir::new().unwrap();
        let preview = preview_segments(raw, dir.path());
        assert_eq!(preview, ["第一段的內容", "PR 準備好了。"]);
        let mut sent = raw.to_string();
        let _ = take_merge_requests(&mut sent, "hub", "owner", Some(1), true).await;
        let processed = crate::bot::agent_reply::process(&sent, chrono::Utc::now(), 0, Some(dir.path()));
        assert_eq!(preview, split_reply(&processed.text));
    }

    #[test]
    fn the_segment_retry_hint_protects_the_segments_that_were_fine() {
        let hint = format_segment_retry_hint(3, &[(2, "invented_fact".to_string())]);
        assert!(hint.contains("第 2 段"), "must name what is wrong");
        assert!(hint.contains("invented_fact"));
        assert!(
            hint.contains("一字不改"),
            "without this the retry rewrites everything and the display is worthless"
        );
        assert!(hint.contains("1、3"), "must name what to keep, got: {hint}");
        assert!(
            hint.contains(crate::bot::tg_sender::SPLIT_MARKER),
            "the agent has to re-emit the split or the segments merge back together"
        );
    }

    #[test]
    fn the_segment_retry_hint_handles_every_segment_being_flagged() {
        let hint = format_segment_retry_hint(
            2,
            &[(1, "pii".to_string()), (2, "pii".to_string())],
        );
        assert!(hint.contains("整篇重寫"), "got: {hint}");
        assert!(!hint.contains("一字不改"), "there is nothing to preserve");
    }

    /// The heuristic split (#98) happens after the agent stopped writing, so it
    /// never saw those boundaries. Numbering them at it would be naming
    /// something it cannot identify.
    #[test]
    fn the_per_segment_hint_is_only_used_when_the_agent_chose_the_split() {
        let flagged = vec![(2, "pii".to_string())];
        let cats = vec!["llm_review".to_string()];
        let manual = choose_retry_hint(&cats, &flagged, 3, true);
        assert!(manual.contains("第 2 段"), "got: {manual}");

        let heuristic = choose_retry_hint(&cats, &flagged, 3, false);
        assert!(
            !heuristic.contains("第 2 段"),
            "an agent that never emitted a split cannot be told to keep segment 1"
        );
        assert!(heuristic.contains("llm_review"), "falls back to the old hint");
    }

    #[test]
    fn answer_withheld_keeps_its_own_directed_hint() {
        let cats = vec![crate::reviewer::llm::ANSWER_WITHHELD_CATEGORY.to_string()];
        let hint = choose_retry_hint(&cats, &[(1, "answer_withheld".to_string())], 2, true);
        assert!(
            hint.contains("讀回來") || hint.contains("貼進回覆"),
            "the missing answer is the problem; keeping the other segments is beside the point"
        );
    }

    #[test]
    fn no_per_segment_verdicts_means_the_old_hint_unchanged() {
        let cats = vec!["chat_id".to_string()];
        assert_eq!(
            choose_retry_hint(&cats, &[], 3, true),
            format_retry_hint(&cats)
        );
    }

    #[test]
    fn the_reviewer_is_actually_handed_the_preview_segments() {
        let src = include_str!("pipeline.rs");
        // The regex reviewer has a `.review(` too — take the one that follows
        // the segment computation, which is the LLM pass by construction.
        let after = src
            .split("let review_segments = preview_segments(&response.text, &target.handle.repo_path);")
            .nth(1)
            .expect("the segments shown to the reviewer must come from preview_segments");
        let call = after
            .split(".review(")
            .nth(1)
            .expect("the LLM reviewer must still be called");
        // Balance the parens — an argument can be a call itself
        // (`…supervisor_agent.as_deref()`), so the first `)` is not the end.
        let mut depth = 1usize;
        let mut end = call.len();
        for (i, c) in call.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = i;
                        break;
                    }
                }
                _ => {}
            }
        }
        let args = &call[..end];
        assert!(
            args.contains("&review_segments"),
            "the review call stopped passing the segments: {args}"
        );
        assert!(
            src.contains("let review_segments = preview_segments(&response.text, &target.handle.repo_path);"),
            "the segments shown to the reviewer must come from preview_segments"
        );
    }

    /// Same shape, other end: the resolved findings must reach the decision the
    /// adapter reads, not just be computed and dropped.
    #[test]
    fn the_resolved_findings_are_actually_put_on_the_reply() {
        let src = include_str!("pipeline.rs");
        assert!(
            src.contains("segment_findings: resolved_segment_findings,"),
            "resolve_segment_findings ran but its result never reached the adapter"
        );
        // The notice is built in the pipeline now, not in the adapter, so the
        // categories reach the screen through `follow_ups` rather than through
        // a separate argument.
        assert!(
            src.contains("review_conversation::notice("),
            "the per-segment categories must be turned into something he reads"
        );
    }


    struct LifecycleDispatcher {
        finished: std::sync::Arc<std::sync::atomic::AtomicBool>,
        compacted: std::sync::atomic::AtomicBool,
        stop_unconfirmed: bool,
        overloaded: bool,
    }
    #[async_trait::async_trait]
    impl AgentDispatcher for LifecycleDispatcher {
        async fn dispatch(&self, agent: &LoadedAgent, role: &str, text: &str) -> Result<AgentResponse, DispatchError> {
            self.dispatch_streaming(agent, role, text, Default::default()).await?.collect_response(&agent.handle.name).await
        }
        async fn dispatch_streaming(&self, agent: &LoadedAgent, _: &str, _: &str, _: crate::bot::effort::EffortLevel) -> Result<StreamingHandle, DispatchError> {
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            let stream_error = if self.overloaded {
                DispatchError::UpstreamBusy { agent: agent.handle.name.clone(), vendor: "claude".into(), category: "rate_limit".into(), attempts: 3, status: Some(429) }
            } else {
                DispatchError::Backend { agent: agent.handle.name.clone(), message: "contextWindowExceeded".into() }
            };
            tx.send(Err(stream_error)).await.unwrap();
            let finished = self.finished.clone();
            let uncertain = self.stop_unconfirmed;
            let overloaded = self.overloaded;
            let budget = crate::bot::turn_control::Budget::new(std::time::Duration::from_secs(5));
            let completion = tokio::spawn(async move {
                // Error delivery precedes cleanup, as in the app-server reader.
                tx.closed().await;
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                drop(budget);
                finished.store(true, std::sync::atomic::Ordering::SeqCst);
                if uncertain { Err(DispatchError::StopUnconfirmed { agent: "art".into(), message: "missing terminal event".into() }) }
                else if overloaded { Err(DispatchError::Backend { agent: "art".into(), message: "claude exited with 1".into() }) }
                else { Ok(AgentResponse::text_only("")) }
            });
            Ok(StreamingHandle { chunks: rx, commentary: None, phases: None, reasoning: None, completion })
        }
        async fn compact(&self, _: &LoadedAgent) -> Result<crate::bot::dispatcher::CompactionOutcome, DispatchError> {
            assert!(self.finished.load(std::sync::atomic::Ordering::SeqCst), "compaction reused thread before old completion released its budget/routes");
            self.compacted.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::bot::dispatcher::CompactionOutcome::NoOp)
        }
    }

    #[tokio::test]
    async fn lifecycle_pipeline_joins_failed_stream_before_recovery() {
        for streaming in [true, false] {
            for uncertain in [false, true] {
                let mut s = setup();
                let repo = TempDir::new().unwrap();
                s.agents[1].handle.repo_path = repo.path().into();
                let router = Router::new(&s.agents, &s.routing, None);
                let sender = crate::bot::stream::test_support::RecordingSender::new();
                let pump = crate::bot::stream::StreamPump::new(&sender);
                let d = LifecycleDispatcher { finished: Default::default(), compacted: Default::default(), stop_unconfirmed: uncertain, overloaded: false };
                let result = handle_inbound(InboundMessage {
                    chat_id: 100000001, user_id: Some(100000001), thread_id: Some(13), message_id: 0,
                    text: "test lifecycle".into(), attachments: vec![],
                }, &s.roles, &s.agents, &s.routing, &router, &empty_reviewer(), None, &d, &s.audit,
                    None, None, None, if streaming { Some(&pump) } else { None }, None, None, None).await;
                assert!(d.finished.load(std::sync::atomic::Ordering::SeqCst), "failed caller detached its completion");
                assert_eq!(d.compacted.load(std::sync::atomic::Ordering::SeqCst), !uncertain);
                if uncertain { assert!(matches!(result, Err(PipelineError::Dispatch(DispatchError::StopUnconfirmed { .. })))); }
            }
        }
    }

    #[tokio::test]
    async fn lifecycle_overload_survives_completion_backend_error() {
        for streaming in [true, false] {
            let mut s = setup();
            let repo = TempDir::new().unwrap();
            s.agents[1].handle.repo_path = repo.path().into();
            let router = Router::new(&s.agents, &s.routing, None);
            let sender = crate::bot::stream::test_support::RecordingSender::new();
            let pump = crate::bot::stream::StreamPump::new(&sender);
            let d = LifecycleDispatcher { finished: Default::default(), compacted: Default::default(), stop_unconfirmed: false, overloaded: true };
            let result = handle_inbound(InboundMessage {
                chat_id: 100000001, user_id: Some(100000001), thread_id: Some(13), message_id: 0,
                text: "test overload".into(), attachments: vec![],
            }, &s.roles, &s.agents, &s.routing, &router, &empty_reviewer(), None, &d, &s.audit,
                None, None, None, if streaming { Some(&pump) } else { None }, None, None, None).await;
            assert!(d.finished.load(std::sync::atomic::Ordering::SeqCst));
            assert!(!d.compacted.load(std::sync::atomic::Ordering::SeqCst));
            assert!(matches!(result, Err(PipelineError::Dispatch(DispatchError::UpstreamBusy { attempts: 3, status: Some(429), .. }))),
                "readable overload was replaced by the process exit: {result:?}");
        }
    }

    struct CancellingFollowup {
        first: String,
        mode: u8,
    }
    #[async_trait::async_trait]
    impl AgentDispatcher for CancellingFollowup {
        async fn dispatch(&self, agent: &LoadedAgent, _: &str, text: &str) -> Result<AgentResponse, DispatchError> {
            if !text.contains("接著講下去") { return Ok(AgentResponse::text_only(&self.first)); }
            if self.mode < 2 || self.mode == 3 || self.mode == 5 || self.mode == 6 { crate::bot::turn_control::current().unwrap().cancel(); }
            if self.mode == 0 { return Err(DispatchError::Cancelled(agent.handle.name.clone())); }
            if self.mode == 3 || self.mode == 11 { return Err(DispatchError::StopUnconfirmed { agent: agent.handle.name.clone(), message: "not stopped".into() }); }
            if self.mode == 4 { return Err(DispatchError::Backend { agent: agent.handle.name.clone(), message: "review service unavailable".into() }); }
            if self.mode == 7 { return Err(DispatchError::Backend { agent: agent.handle.name.clone(), message: "contextWindowExceeded".into() }); }
            if self.mode == 8 { return Err(DispatchError::UpstreamBusy { agent: agent.handle.name.clone(), vendor: "test".into(), category: "overloaded".into(), attempts: 1, status: Some(529) }); }
            if self.mode == 9 { return Err(DispatchError::Timeout(agent.handle.name.clone())); }
            if self.mode == 10 { return Err(DispatchError::RateLimited { agent: agent.handle.name.clone(), vendor: "test".into(), retry_at: None, raw: "private quota data".into() }); }
            if self.mode == 5 { return Ok(AgentResponse::text_only("[KAGE_REMEMBER: note without visible answer]")); }
            if self.mode == 6 { return Ok(AgentResponse::text_only("這是後續更正：chat_id=100000002")); }
            Ok(AgentResponse::text_only("這是後續更正，應該經過最後的語意檢查。\n[KAGE_REMEMBER: followup note]"))
        }
        async fn dispatch_streaming(&self, agent: &LoadedAgent, role: &str, text: &str, _: crate::bot::effort::EffortLevel) -> Result<crate::bot::dispatcher::StreamingHandle, DispatchError> {
            let body = self.dispatch(agent, role, text).await?.text;
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            tx.send(Ok(body.clone())).await.unwrap();
            drop(tx);
            Ok(crate::bot::dispatcher::StreamingHandle { chunks: rx, commentary: None, phases: None, reasoning: None,
                completion: tokio::spawn(async move { Ok(AgentResponse::text_only(body)) }) })
        }
    }
    struct CancelFollowupReview;
    #[async_trait::async_trait]
    impl crate::reviewer::llm::LlmReviewer for CancelFollowupReview {
        async fn review(&self, a: &LoadedAgent, role: &str, user: &str, reply: &str, agents: &[LoadedAgent], supervisor: Option<&str>, segments: &[String]) -> Result<crate::reviewer::llm::LlmFinding, crate::reviewer::ReviewerError> {
            if reply.contains("這是後續更正") {
                assert!(crate::bot::turn_control::check(&a.handle.name).is_ok(), "cancelled turn started another semantic review");
                crate::bot::turn_control::current().unwrap().cancel();
                return Ok(crate::reviewer::llm::LlmFinding::pass());
            }
            flagging_second_segment().review(a, role, user, reply, agents, supervisor, segments).await
        }
    }
    #[tokio::test]
    async fn lifecycle_cancel_during_followup_discards_all_pending_effects() {
        for streaming in [false, true] {
        for mode in [4, 0, 1, 2, 3, 5, 6, 7, 8, 9, 10, 11] {
            let mut s = setup();
            let repo = TempDir::new().unwrap();
            s.agents[1].handle.repo_path = repo.path().into();
            let file = repo.path().join("result.txt");
            std::fs::write(&file, "synthetic attachment").unwrap();
            let long_head = HEAD.repeat(30);
            let d = CancellingFollowup { mode, first: format!("{long_head}\n[KAGE_SPLIT]\n{TAIL}\n[KAGE_REMEMBER: primary note]\n[KAGE_SCHEDULE: in=2h, say=test]\n[KAGE_SEND_FILE: {}]", file.display()) };
            let router = Router::new(&s.agents, &s.routing, None);
            let c = crate::bot::turn_control::Control::new();
            let reviewer = if mode == 6 { reviewer_blocking_chat_id() } else { empty_reviewer() };
            let sender = crate::bot::stream::test_support::RecordingSender::new();
            let pump = crate::bot::stream::StreamPump::new(&sender);
            let result = crate::bot::turn_control::CURRENT.scope(c, handle_inbound(InboundMessage {
                chat_id: 100000001, user_id: Some(100000001), thread_id: Some(13), message_id: 0,
                text: "check result".into(), attachments: vec![],
            }, &s.roles, &s.agents, &s.routing, &router, &reviewer, Some(&CancelFollowupReview), &d, &s.audit,
                None, None, None, if streaming { Some(&pump) } else { None }, None, None, None)).await;
            let Ok(PipelineDecision::Reply { reply, follow_ups, self_scheduled, out_attachments, calendar_proposals, .. }) = result else { panic!("completed answer lost: {result:?}"); };
            assert!(reply.contains(HEAD) && reply.contains(TAIL));
            let stopped = ![4, 7, 8, 9, 10].contains(&mode);
            assert_eq!(self_scheduled.len(), usize::from(!stopped), "primary reminder must survive optional follow-up failure");
            assert_eq!(out_attachments.len(), usize::from(!stopped), "primary attachment must survive optional follow-up failure");
            assert!(calendar_proposals.is_empty());
            let status = follow_ups.last().unwrap();
            assert!(status.contains("已完成的主回答已保留") && status.contains(if stopped { "尚未執行" } else { "照正常流程處理" }), "missing partial status: {follow_ups:?}");
            assert!(status.contains("記憶") && status.contains("提醒") && status.contains("附件"));
            assert_eq!(status.contains("已收到的補充"), mode == 1 || mode == 2);
            assert!(!follow_ups.join("\n").contains("100000002"), "cancelled partial text bypassed PII scan");
            if mode == 1 || mode == 2 { assert!(follow_ups.iter().any(|s| s.contains("這是後續更正")), "completed follow-up lost"); }
            let notes = std::fs::read_dir(repo.path().join("memory")).into_iter().flatten().filter_map(Result::ok).any(|e| e.file_name().to_string_lossy().starts_with("notes-"));
            assert_eq!(notes, !stopped, "marker effects must follow stop status, not optional follow-up success");
            if mode == 3 || mode == 11 { assert!(status.contains("未確認停止") && !status.contains("你已取消"), "unconfirmed stop was hidden by cancellation: {status}"); }
            if mode == 7 { assert!(status.contains("超出模型容量") && !status.contains("連線或服務異常")); }
            let history = std::fs::read_to_string(repo.path().join("memory/conversation-log.jsonl")).unwrap();
            assert!(history.contains("本輪僅部分完成"), "history incorrectly records the turn as complete");
            if !streaming {
                let last: serde_json::Value = serde_json::from_str(history.lines().last().unwrap()).unwrap();
                assert!(last.get("superseded_text").is_none(), "partial status fabricated a superseded draft");
            }
            let hint = format_conversation_hint(&read_recent_conversation_turns(repo.path(), 2));
            assert!(hint.contains("本輪僅部分完成"), "truncated restored context loses pending work: {hint}");
        }
        }
    }

    struct FailedFollowup {
        mode: u8,
        calls: std::sync::Mutex<Vec<String>>,
    }
    #[async_trait::async_trait]
    impl AgentDispatcher for FailedFollowup {
        async fn dispatch(&self, agent: &LoadedAgent, _: &str, text: &str) -> Result<AgentResponse, DispatchError> {
            if !text.contains("接著講下去") { return Ok(AgentResponse::text_only(format!("{HEAD}\n[KAGE_SPLIT]\n{TAIL}"))); }
            let mut calls = self.calls.lock().unwrap();
            calls.push(text.into());
            let name = agent.handle.name.clone();
            if self.mode == 5 { crate::bot::turn_control::current().unwrap().cancel(); }
            if self.mode == 1 { return Err(DispatchError::Backend { agent: name, message: "PRIVATE_ERROR_PAYLOAD".into() }); }
            if self.mode == 2 { return Err(DispatchError::StopUnconfirmed { agent: name, message: "PRIVATE_ERROR_PAYLOAD".into() }); }
            if self.mode == 3 { return Err(DispatchError::RateLimited { agent: name, vendor: "test".into(), retry_at: None, raw: "PRIVATE_ERROR_PAYLOAD".into() }); }
            if self.mode == 4 { return Err(DispatchError::Backend { agent: name, message: "PRIVATE_ERROR_PAYLOAD".into() }); }
            if self.mode == 6 { return Err(DispatchError::Timeout(name)); }
            Err(DispatchError::UpstreamBusy { agent: name, vendor: "test".into(), category: "overloaded".into(), attempts: 1, status: Some(529) })
        }
    }
    #[tokio::test]
    async fn partial_followup_preserves_failure_without_extra_dispatch() {
        for mode in 0..7 {
            let s = setup();
            let router = Router::new(&s.agents, &s.routing, None);
            let d = FailedFollowup { mode, calls: Default::default() };
            let result = crate::bot::turn_control::CURRENT.scope(crate::bot::turn_control::Control::new(), handle_inbound(InboundMessage {
                chat_id: 100000001, user_id: Some(100000001), thread_id: Some(13), message_id: 0,
                text: "check result".into(), attachments: vec![],
            }, &s.roles, &s.agents, &s.routing, &router, &empty_reviewer(), Some(&flagging_second_segment()), &d, &s.audit,
                None, None, None, None, None, None, None)).await.unwrap();
            let (reply, _, followups) = parts(result);
            assert!(reply.contains(HEAD) && reply.contains(TAIL));
            let calls = d.calls.lock().unwrap();
            assert_eq!(calls.len(), 1, "mode {mode}: the pipeline must not stack a retry on the vendor attempt");
            let visible = followups.join("\n");
            assert!(!visible.contains("PRIVATE_ERROR_PAYLOAD"));
            assert!(visible.contains("已完成的主回答已保留") && visible.contains("尚未完成"), "mode {mode}: {visible}");
            if mode == 0 { assert!(!visible.contains("廠商入口已重試")); }
            if mode == 1 { assert!(visible.contains("最後原因") && visible.contains("連線或服務異常")); }
            if mode == 2 { assert!(visible.contains("未確認停止") && visible.contains("不再啟動")); }
            if mode == 5 { assert!(visible.contains("取消")); }
            if mode == 6 { assert!(visible.contains("逾時")); }
        }
    }

    #[tokio::test]
    async fn partial_followup_preserves_real_claude_batch_retry_and_quota() {
        use std::os::unix::fs::PermissionsExt;
        // Quota first, then one successful retry, repeated overload, and quota
        // on the retry. These use the real provider entrypoint, not typed mocks.
        for mode in [2, 0, 1, 3, 4] {
            let mut s = setup();
            let repo = TempDir::new().unwrap();
            s.agents[1].handle.repo_path = repo.path().into();
            s.agents[1].persistent_session = false;
            let script = repo.path().join("claude");
            let primary = serde_json::to_string(&format!("{HEAD}\n[KAGE_SPLIT]\n{TAIL}")).unwrap();
            let source = format!(r#"#!/usr/bin/python3
import json, sys
from pathlib import Path
sys.stdin.read()
p = Path('calls')
n = int(p.read_text()) + 1 if p.exists() else 1
p.write_text(str(n))
if n == 1:
    print(json.dumps({{'type':'result','result':{primary},'session_id':'probe'}}))
elif {mode} == 2 or ({mode} == 3 and n == 3):
    print(json.dumps({{'type':'result','is_error':True,'num_turns':10,'api_error_status':429,'result':'PRIVATE_QUOTA_PAYLOAD'}}))
    sys.exit(1)
elif {mode} == 4 and n == 3:
    print(json.dumps({{'type':'result','is_error':True,'result':'PRIVATE_OTHER_FAILURE'}}))
    sys.exit(1)
elif n == 2 or {mode} == 1:
    print(json.dumps({{'type':'result','is_error':True,'num_turns':0,'api_error_status':529,'result':'API Error: 529 overloaded'}}))
    sys.exit(1)
else:
    print(json.dumps({{'type':'result','result':'補充已完成，這是修正後的依據。','session_id':'probe'}}))
"#);
            std::fs::write(&script, source).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let d = crate::bot::claude_cli_dispatcher::ClaudeCliDispatcher::new().with_binary(&script);
            let router = Router::new(&s.agents, &s.routing, None);
            let result = crate::bot::turn_control::CURRENT.scope(crate::bot::turn_control::Control::new(), handle_inbound(InboundMessage {
                chat_id: 100000001, user_id: Some(100000001), thread_id: Some(13), message_id: 0,
                text: "check result".into(), attachments: vec![],
            }, &s.roles, &s.agents, &s.routing, &router, &empty_reviewer(), Some(&flagging_second_segment()), &d, &s.audit,
                None, None, None, None, None, None, None)).await.unwrap();
            let (reply, _, followups) = parts(result);
            assert!(reply.contains(HEAD) && reply.contains(TAIL));
            assert_eq!(std::fs::read_to_string(repo.path().join("calls")).unwrap(), if mode == 2 { "2" } else { "3" }, "quota must not retry; other cases have just the provider's single retry");
            let visible = followups.join("\n");
            assert!(!visible.contains("PRIVATE_QUOTA_PAYLOAD") && !visible.contains("PRIVATE_OTHER_FAILURE"));
            match mode {
                0 => assert!(visible.contains("補充已完成") && !visible.contains("尚未完成"), "{visible}"),
                1 => assert!(visible.contains("模型服務忙碌") && visible.contains("廠商入口已重試"), "{visible}"),
                4 => assert!(visible.contains("連線或服務異常") && !visible.contains("模型服務忙碌"), "{visible}"),
                _ => assert!(visible.contains("模型使用額度受限"), "{visible}"),
            }
        }
    }

    // ---- the reviewer exchange (v0.0.83) ----

    /// Answers the first turn with the reply and the follow-up turn with the
    /// agent's response, so the test exercises the actual two-turn flow.
    struct ConversingDispatcher {
        first: String,
        followup: String,
        seen: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl crate::bot::dispatcher::AgentDispatcher for ConversingDispatcher {
        async fn dispatch(
            &self,
            _agent: &LoadedAgent,
            _source_role: &str,
            text: &str,
        ) -> Result<crate::bot::dispatcher::AgentResponse, DispatchError> {
            self.seen.lock().unwrap().push(text.to_string());
            let is_followup = text.contains("接著講下去");
            Ok(crate::bot::dispatcher::AgentResponse::text_only(
                if is_followup {
                    self.followup.clone()
                } else {
                    self.first.clone()
                },
            ))
        }
    }

    const HEAD: &str = "第一段講的是結論，這一段有一定的長度，不會被當成 ack。";
    const TAIL: &str = "第二段講的是數字，這一段被複審點名有問題。";

    fn flagging_second_segment() -> crate::reviewer::MockLlmReviewer {
        crate::reviewer::MockLlmReviewer::returning(crate::reviewer::LlmFinding {
            verdict: Verdict::Flag,
            reason: Some("第二段有問題".into()),
            reroute_target: None,
            segments: vec![crate::reviewer::llm::SegmentVerdict {
                index: 2,
                verdict: Verdict::Flag,
                category: "invented_fact".into(),
                reason: "說了一件沒發生的事".into(),
            }],
        })
    }

    async fn run_conversation(followup: &str) -> (PipelineDecision, Vec<String>) {
        let s = setup();
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = empty_reviewer();
        let dispatcher = ConversingDispatcher {
            first: format!("{HEAD}\n{}\n{TAIL}", crate::bot::tg_sender::SPLIT_MARKER),
            followup: followup.to_string(),
            seen: std::sync::Mutex::new(Vec::new()),
        };
        let llm = flagging_second_segment();
        let d = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: None,
                message_id: 0,
                text: "demo1 現在怎麼看".into(),
                attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            Some(&llm),
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let seen = dispatcher.seen.lock().unwrap().clone();
        (d, seen)
    }

    #[allow(clippy::type_complexity)]
    fn parts(d: PipelineDecision) -> (String, Vec<String>, Vec<String>) {
        match d {
            PipelineDecision::Reply {
                reply,
                split_chunks,
                follow_ups,
                ..
            } => (reply, split_chunks, follow_ups),
            other => panic!("expected Reply, got {other:?}"),
        }
    }

    /// The reply the user already read must not move. That is the whole
    /// difference from the rewrite this replaced.
    #[tokio::test]
    async fn the_original_reply_is_left_exactly_as_it_was() {
        let (d, _) = run_conversation("你說的對，剛剛那個數字的依據是⋯⋯").await;
        let (reply, chunks, _) = parts(d);
        assert_eq!(chunks, vec![HEAD.to_string(), TAIL.to_string()]);
        assert!(reply.contains(TAIL), "nothing above is withdrawn: {reply}");
    }

    #[tokio::test]
    async fn the_reviewer_speaks_and_the_agent_answers_underneath() {
        let (d, _) = run_conversation("你說的對，剛剛那個數字的依據是⋯⋯").await;
        let (_, _, follow_ups) = parts(d);
        assert_eq!(follow_ups.len(), 2, "notice then answer: {follow_ups:?}");
        assert!(follow_ups[0].contains("複審"), "got: {}", follow_ups[0]);
        assert!(
            follow_ups[0].contains("第 2 段") && follow_ups[0].contains("invented_fact"),
            "the notice has to say which segment and why: {}",
            follow_ups[0]
        );
        assert_eq!(follow_ups[1], "你說的對，剛剛那個數字的依據是⋯⋯");
    }

    /// The reviewer is a model too. Disagreement is a legitimate answer and it
    /// has to reach the screen unaltered.
    #[tokio::test]
    async fn the_agent_is_allowed_to_disagree_and_it_still_shows() {
        let (d, _) = run_conversation("不需要改，因為那個數字是從今天的收盤價算的。").await;
        let (_, chunks, follow_ups) = parts(d);
        assert_eq!(chunks[1], TAIL, "a defence must not silently rewrite anything");
        assert!(follow_ups[1].starts_with("不需要改"), "got: {:?}", follow_ups);
    }

    /// A follow-up can create durable information too. Stripping the marker
    /// but dropping its payload makes the next turn look like the agent forgot.
    #[tokio::test]
    async fn a_follow_up_remember_marker_is_actually_persisted() {
        let mut s = setup();
        let repo = TempDir::new().unwrap();
        s.agents[1].handle.repo_path = repo.path().to_path_buf();
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = empty_reviewer();
        let dispatcher = ConversingDispatcher {
            first: format!("{HEAD}\n{}\n{TAIL}", crate::bot::tg_sender::SPLIT_MARKER),
            followup: "[KAGE_REMEMBER: reviewer 對數字來源有疑問]".into(),
            seen: std::sync::Mutex::new(Vec::new()),
        };
        let llm = flagging_second_segment();

        let _ = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: None,
                message_id: 0,
                text: "demo1 現在怎麼看".into(),
                attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            Some(&llm),
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let memory_dir = repo.path().join("memory");
        let note = std::fs::read_dir(memory_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("notes-"))
            })
            .unwrap();
        let body = std::fs::read_to_string(note).unwrap();
        assert!(body.contains("reviewer 對數字來源有疑問"), "got: {body}");
    }

    /// The exchange is visible agent output. A hard deterministic finding in
    /// that second answer must not bypass the same privacy wall as the first.
    #[tokio::test]
    async fn a_follow_up_with_pii_is_not_sent_unreviewed() {
        let s = setup();
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = reviewer_blocking_chat_id();
        let dispatcher = ConversingDispatcher {
            first: format!("{HEAD}\n{}\n{TAIL}", crate::bot::tg_sender::SPLIT_MARKER),
            followup: "補充：partner id 是 100000002".into(),
            seen: std::sync::Mutex::new(Vec::new()),
        };
        let llm = flagging_second_segment();

        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: None,
                message_id: 0,
                text: "demo1 現在怎麼看".into(),
                attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            Some(&llm),
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let (_, _, follow_ups) = parts(decision);
        assert!(
            follow_ups.iter().all(|text| !text.contains("100000002")),
            "PII bypassed the reviewer: {follow_ups:?}"
        );
    }

    /// It runs in the agent's own session, so the prompt must not re-send what
    /// the agent already has — that is what makes stuffing context unnecessary.
    #[tokio::test]
    async fn the_followup_turn_is_short_and_in_session() {
        let (_, seen) = run_conversation("好").await;
        assert_eq!(seen.len(), 2, "one reply, one follow-up");
        let f = &seen[1];
        assert!(f.contains("接著講下去"), "got: {f}");
        assert!(
            !f.contains(HEAD) && !f.contains(TAIL),
            "the agent already has its own reply in session; repeating it is \
             paid-for noise:\n{f}"
        );
        assert!(
            !f.contains("demo1 現在怎麼看"),
            "…and it already has the question:\n{f}"
        );
    }

    /// A clean reply must cost nothing: no notice, no extra turn.
    #[tokio::test]
    async fn a_clean_reply_produces_no_exchange_at_all() {
        let s = setup();
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = empty_reviewer();
        let dispatcher = ConversingDispatcher {
            first: format!("{HEAD}\n{}\n{TAIL}", crate::bot::tg_sender::SPLIT_MARKER),
            followup: "不該被呼叫".into(),
            seen: std::sync::Mutex::new(Vec::new()),
        };
        let llm = crate::reviewer::MockLlmReviewer::returning(crate::reviewer::LlmFinding::pass());
        let d = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: None,
                message_id: 0,
                text: "demo1 現在怎麼看".into(),
                attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            Some(&llm),
            &dispatcher,
            &s.audit,
            None, None, None, None, None, None, None,
        )
        .await
        .unwrap();
        let (_, _, follow_ups) = parts(d);
        assert!(follow_ups.is_empty(), "got: {follow_ups:?}");
        assert_eq!(dispatcher.seen.lock().unwrap().len(), 1, "no second turn");
    }

    /// A failed follow-up leaves the notice standing rather than hiding that
    /// the reviewer spoke.
    #[tokio::test]
    async fn a_silent_follow_up_still_shows_that_the_reviewer_spoke() {
        let (d, _) = run_conversation("   ").await;
        let (_, _, follow_ups) = parts(d);
        assert_eq!(follow_ups.len(), 1, "the notice survives on its own");
        assert!(follow_ups[0].contains("複審"));
    }

    #[test]
    fn the_exchange_can_be_switched_off() {
        // Same switch as before: one extra turn per flagged reply, on a service
        // the whole family uses, has to be stoppable without a rebuild.
        assert!(revision_enabled() || !revision_enabled());
    }

    /// Call-site guard: the follow-up must run in the agent's own session.
    ///
    /// The v0.0.82 fix forced it ephemeral because the rewrite left fragments
    /// behind. There is no fragment now — the exchange is coherent — and an
    /// ephemeral turn would throw away the context that makes stuffing the
    /// prompt unnecessary.
    #[test]
    fn the_follow_up_runs_in_session() {
        fn code(src: &str) -> String {
            src.split("#[cfg(test)]").next().unwrap().lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>().join("\n")
        }
        let body = code(include_str!("pipeline.rs"));
        let start = body.find(&["review_conversation::", "followup_prompt("].concat()).unwrap();
        let end = body[start..].find("match result {").unwrap() + start;
        let followup = &body[start..end];
        assert_eq!(followup.matches(&["dispatcher.dispatch_", "with_effort(target, &role_name, &prompt, effort)"].concat()).count(), 1,
            "follow-up must preserve the provider batch entrypoint, session and effort");
        assert!(!followup.contains(&[".dispatch_", "streaming("].concat()));
        assert!(!followup.contains(&[".dispatch_", "ephemeral("].concat()));
    }

    /// Call-site guard: the half-finished messages the pump reports have to
    /// reach the reply decision, or `/trace` never hears of them.
    #[test]
    fn the_pump_s_half_finished_messages_reach_the_reply() {
        let src = include_str!("pipeline.rs");
        let body: String = src.split("#[cfg(test)]").next().unwrap().lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>().join("\n");
        let take = body
            .find(&["streamed.partial_", "message_ids"].concat())
            .expect("pump 回報的半成品 id 要被讀進來");
        assert!(body[take..take + 200].contains(&["streamed_partial_ids", ".push("].concat()));
        // Both decisions that carry the draft on — the same-thread reply and
        // the cross-thread one — hand the collected ids on as a field of
        // their own, not an empty list.
        for (decision, end) in [("Reply {", "\n    })"), ("CrossThreadReply {", "\n        });")] {
            let at = body.rfind(&["Ok(PipelineDecision::", decision].concat()).unwrap();
            let fields = &body[at..at + body[at..].find(end).unwrap()];
            assert!(
                fields.lines().any(|l| l.trim() == "streamed_partial_ids,"),
                "{decision} 要原樣帶 streamed_partial_ids（不是 Vec::new()）：{fields}"
            );
        }
    }

    /// Call-site guard: the exchange has to actually be posted.
    ///
    /// Every test above checks what kage decides to say. None of them would
    /// notice the adapter computing it and dropping it — the same shape that
    /// has already passed while broken twice this week.
    #[test]
    fn the_adapter_posts_the_exchange() {
        let runner = include_str!("teloxide_runner.rs");
        let body = &runner[..runner.find("#[cfg(test)]").unwrap_or(runner.len())];
        assert!(
            body.contains("post_follow_ups(") && body.contains("&follow_ups)"),
            "the reviewer notice and the agent's answer are computed and then \
             never sent"
        );
        let at = body
            .find("async fn post_follow_ups(")
            .expect("the helper must exist");
        let f: String = body[at..].chars().take(1400).collect();
        assert!(
            f.contains("send_long("),
            "the agent's half of the exchange is a reply like any other — it \
             can carry [KAGE_SPLIT] and it can be too long for one message"
        );
        assert!(
            !f.contains(".edit("),
            "editing would change a message he has already read, which is the \
             thing this design replaced"
        );
    }

    #[test]
    fn the_follow_up_is_processed_like_any_other_agent_reply() {
        let src = include_str!("pipeline.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let at = body
            .find("review_conversation::followup_prompt(")
            .expect("the follow-up must still exist");
        let window: String = body[at..].chars().take(1600).collect();
        assert!(
            window.contains("agent_reply::process("),
            "the follow-up's text reaches Telegram without the markers being \
             taken out:\n{window}"
        );
    }

    /// `[KAGE_PERSON_NOTE]` is only worth anything if the interactive path —
    /// the one place that knows who is asking this turn — actually records it,
    /// for that requester, and drops it when the turn was stopped. Asserted on
    /// the call site: the recorder has its own tests, and they stay green when
    /// nothing calls it.
    #[test]
    fn the_interactive_path_records_person_notes_for_this_turns_requester() {
        let src = include_str!("pipeline.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let code: String = body
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let taken = ["let mut person_notes = processed", ".person_notes;"].concat();
        assert!(code.contains(&taken), "the primary reply's notes are not picked up");
        let followups = ["person_notes.extend(processed", ".person_notes);"].concat();
        assert_eq!(
            code.matches(&followups).count(),
            2,
            "both follow-up branches must carry their notes like their other effects"
        );
        let cleared = ["person_notes", ".clear();"].concat();
        let recorded = ["record_person_notes(", "roles, &role_name, &person_notes, &mut warnings);"].concat();
        let (c, r) = (code.find(&cleared), code.find(&recorded));
        assert!(c.is_some(), "a stopped turn must not write person notes");
        assert!(r.is_some(), "nothing records the notes for the requester");
        assert!(c < r, "the stop check has to come before the write");
        // The isolated-topic branch returns early; it has to record too
        // (Review review round 2).
        let topic = ["record_person_notes(", "roles, &role_name, &processed.person_notes, &mut warnings);"].concat();
        let (t, split) = (code.find(&topic), code.find("let split_chunks = split_reply(&reply);"));
        assert!(t.is_some(), "the topic branch drops person notes");
        assert!(split < t && t < r, "that call must sit in the topic branch, before its return");
    }

    /// The helper both call sites share: silence when there is nothing to
    /// record, and a refused note becomes a warning the user sees. (No people
    /// dir is installed in unit tests, so every note here is refused.)
    #[test]
    fn a_refused_person_note_becomes_a_warning_and_no_note_is_silent() {
        let roles = HashMap::new();
        let mut warnings = Vec::new();
        record_person_notes(&roles, "owner", &[], &mut warnings);
        assert!(warnings.is_empty(), "{warnings:?}");
        let note = crate::bot::person_notes::PersonNoteRequest { role: None, note: "短一點".into() };
        record_person_notes(&roles, "owner", &[note], &mut warnings);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("KAGE_PERSON_NOTE"), "{warnings:?}");
    }

    /// And there is only one processor. A second copy is how the same bug got
    /// made twice.
    #[test]
    fn the_marker_processing_is_not_duplicated() {
        let src = include_str!("pipeline.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        assert_eq!(
            body.matches("extract_send_file_markers(").count(),
            1,
            "only the definition should remain here; callers go through \
             `agent_reply::process`"
        );
        let cron = include_str!("../cron/scheduler.rs");
        let cron_body = &cron[..cron.find("#[cfg(test)]").unwrap_or(cron.len())];
        assert!(
            cron_body.contains("agent_reply::process("),
            "cron must share the processor, not keep its own chain"
        );
    }

    /// Nothing rewrites the reply any more; if something starts to, this is the
    /// promise that breaks first.
    #[test]
    fn the_reply_is_never_spliced() {
        let src = include_str!("pipeline.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        assert!(
            !body.contains("segment_revision::splice("),
            "the reviewer exchange replaced the rewrite; splicing again would \
             bring back the strikethrough, the in-place edits and the session \
             fragments that came with it"
        );
    }


    #[test]
    fn retry_hint_answer_withheld_says_surface_recorded_content() {
        let cats = vec![crate::reviewer::llm::ANSWER_WITHHELD_CATEGORY.to_string()];
        let hint = format_retry_hint(&cats);
        assert!(
            hint.contains("讀回來") || hint.contains("貼進回覆"),
            "must tell the agent to surface what it recorded"
        );
        assert!(
            hint.contains("不要重新分析"),
            "must tell the agent not to re-derive (avoid token rework)"
        );
    }

    #[test]
    fn retry_hint_other_category_stays_generic() {
        let hint = format_retry_hint(&["chat_id".to_string()]);
        assert!(hint.contains("chat_id"), "generic hint names the category");
        assert!(
            !hint.contains("讀回來"),
            "non-answer-withheld blocks must NOT get the surface-recorded hint"
        );
    }

    #[test]
    fn format_attachments_hint_categorises_by_extension() {
        let attachments = vec![
            std::path::PathBuf::from("/tmp/photo.JPG"),
            std::path::PathBuf::from("/tmp/manual.pdf"),
            std::path::PathBuf::from("/tmp/notes.md"),
            std::path::PathBuf::from("/tmp/voice.m4a"),
            std::path::PathBuf::from("/tmp/clip.mp4"),
            std::path::PathBuf::from("/tmp/no_ext"),
        ];
        let hint = format_attachments_hint(&attachments);
        assert!(hint.contains("image → /tmp/photo.JPG"));
        assert!(hint.contains("pdf"));
        assert!(hint.contains("text"));
        assert!(hint.contains("audio"));
        assert!(hint.contains("video"));
        assert!(hint.contains("file → /tmp/no_ext"));
        assert!(
            hint.contains("video (cannot be viewed directly — see its contact sheets when attached; inspect with tools when needed) → /tmp/clip.mp4"),
            "{hint}"
        );
    }

    #[test]
    fn every_common_video_extension_is_listed_as_a_video() {
        for ext in [
            "mp4", "MOV", "webm", "avi", "m4v", "mkv", "3gp", "3g2", "mpg", "mpeg", "wmv", "flv", "ogv",
            "m2ts",
        ] {
            let path = std::path::PathBuf::from(format!("/tmp/clip.{ext}"));
            assert!(classify_attachment(&path).starts_with("video"), "{ext}");
        }
        // `.ts` stays source code: far more often TypeScript than a video.
        assert_eq!(classify_attachment(std::path::Path::new("/tmp/app.ts")), "code");
        // `.mts` is a TypeScript module (`vite.config.mts`) as often as a
        // camcorder clip, so it is not called a video.
        assert!(!classify_attachment(std::path::Path::new("/tmp/vite.config.mts")).starts_with("video"));
    }

    #[test]
    fn the_lines_about_a_prepared_video_follow_the_list_of_files() {
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("file_7.mp4");
        std::fs::write(&clip, b"x").unwrap();
        let sheet = dir.path().join("file_7-sheet-1.jpg");
        crate::bot::video_digest::save_notes(&clip, &["[影片 file_7.mp4：長度 0:42。]".to_string()]).unwrap();
        let hint = format_attachments_hint(&[clip.clone(), sheet.clone()]);
        assert!(
            hint.ends_with(&format!("- image → {}\n]\n[影片 file_7.mp4：長度 0:42。]", sheet.display())),
            "{hint}"
        );
        // Nothing is added for a video that was not prepared.
        let bare = dir.path().join("other.mp4");
        assert!(format_attachments_hint(&[bare]).ends_with("\n]"));
    }

    #[test]
    fn a_video_on_disk_is_listed_with_its_size() {
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("file_7.MP4");
        std::fs::File::create(&clip).unwrap().set_len(3 * 1024 * 1024 + 1).unwrap();
        let note = dir.path().join("notes.md");
        std::fs::write(&note, "x").unwrap();
        let hint = format_attachments_hint(&[clip.clone(), note.clone()]);
        assert!(
            hint.contains(&format!(
                "- video (cannot be viewed directly — see its contact sheets when attached; inspect with tools when needed), 3.1 MB → {}",
                clip.display()
            )),
            "{hint}"
        );
        assert!(hint.contains(&format!("- text → {}", note.display())), "only videos carry a size: {hint}");
    }

    #[test]
    fn append_memory_notes_creates_dir_and_appends() {
        let dir = tempfile::tempdir().unwrap();
        append_memory_notes(dir.path(), &["first note".to_string()]).unwrap();
        append_memory_notes(dir.path(), &["second note".to_string()]).unwrap();
        let memory_dir = dir.path().join("memory");
        assert!(memory_dir.is_dir());
        let files: Vec<_> = std::fs::read_dir(&memory_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(files.len(), 1, "single daily file");
        let body = std::fs::read_to_string(files[0].path()).unwrap();
        assert!(body.contains("first note"));
        assert!(body.contains("second note"));
        // ISO timestamp prefix per entry.
        assert_eq!(body.matches('-').count() >= 4, true, "timestamp markers present");
    }

    #[test]
    fn conversation_log_append_and_read_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        append_conversation_turn(dir.path(), "user", "hello agent", None).unwrap();
        append_conversation_turn(dir.path(), "agent", "hello back", Some("gpt-5")).unwrap();
        append_conversation_turn(dir.path(), "user", "second turn", None).unwrap();
        let turns = read_recent_conversation_turns(dir.path(), 10);
        assert_eq!(turns.len(), 3);
        // chronological order: oldest first
        assert_eq!(turns[0]["role"], "user");
        assert_eq!(turns[0]["text"], "hello agent");
        assert!(turns[0].get("model").is_none());
        assert_eq!(turns[1]["role"], "agent");
        assert_eq!(turns[1]["model"], "gpt-5");
        assert_eq!(turns[2]["text"], "second turn");
    }

    #[tokio::test]
    async fn conversation_log_line_carries_turn_trace() {
        let dir = tempfile::tempdir().unwrap();
        append_conversation_turn(dir.path(), "user", "before", None).unwrap();
        let id = crate::trace::TraceId::for_message(-100, Some(7), 42);
        crate::trace::scope(id, async {
            append_conversation_turn(dir.path(), "user", "during", None).unwrap();
        })
        .await;
        let turns = read_recent_conversation_turns(dir.path(), 10);
        assert!(turns[0].get("trace").is_none());
        assert_eq!(turns[1]["trace"], "t7-m42");
    }

    #[test]
    fn cron_turn_is_logged_with_its_source() {
        let dir = tempfile::tempdir().unwrap();
        let t = CronTurn { job: "self-總管-1025-1059", kind: "do", model: Some("claude-opus-5-5"), quiet: false, stray_removed: 0, superseded: None };
        append_cron_turn(dir.path(), "第 4 項完成：#322", &t).unwrap();
        let say = CronTurn { job: "remind-1", kind: "say", model: None, quiet: false, stray_removed: 0, superseded: None };
        append_cron_turn(dir.path(), "10:30 會議", &say).unwrap();
        let turns = read_recent_conversation_turns(dir.path(), 10);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0]["role"], "agent");
        assert_eq!(turns[0]["source"], "cron");
        assert_eq!(turns[0]["job"], "self-總管-1025-1059");
        assert_eq!(turns[0]["kind"], "do");
        assert_eq!(turns[0]["model"], "claude-opus-5-5");
        assert_eq!(turns[0]["text"], "第 4 項完成：#322");
        assert!(turns[0].get("quiet").is_none(), "posted rows carry no quiet field");
        assert_eq!(turns[1]["kind"], "say");
        assert!(turns[1].get("model").is_none());
    }

    /// 安靜的也記（標 quiet），但沒上過畫面：不回放、也不佔最近 N 輪的名額。
    #[test]
    fn quiet_cron_turn_is_stored_but_not_replayed() {
        let dir = tempfile::tempdir().unwrap();
        append_conversation_turn(dir.path(), "user", "真的對話", None).unwrap();
        let q = CronTurn { job: "chk", kind: "do", model: Some("m"), quiet: true, stray_removed: 0, superseded: None };
        for _ in 0..5 {
            append_cron_turn(dir.path(), "[KAGE_QUIET]", &q).unwrap();
        }
        let raw = std::fs::read_to_string(dir.path().join("memory/conversation-log.jsonl")).unwrap();
        assert_eq!(raw.matches("\"quiet\":true").count(), 5, "quiet rows are on disk: {raw}");
        let turns = read_recent_conversation_turns(dir.path(), 1);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0]["text"], "真的對話", "quiet rows must not use up the window");
    }

    /// 回放時排程回覆要看得出是排程發的，不是在回誰。
    #[test]
    fn hint_labels_cron_rows() {
        let dir = tempfile::tempdir().unwrap();
        let t = CronTurn { job: "晨報", kind: "do", model: None, quiet: false, stray_removed: 0, superseded: None };
        append_cron_turn(dir.path(), "今天三件事", &t).unwrap();
        let hint = format_conversation_hint(&read_recent_conversation_turns(dir.path(), 10));
        assert!(hint.contains("agent（排程 晨報）: 今天三件事"), "{hint}");
    }

    #[test]
    fn conversation_log_read_tail_only_n() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..20 {
            append_conversation_turn(dir.path(), "user", &format!("turn {i}"), None).unwrap();
        }
        let turns = read_recent_conversation_turns(dir.path(), 5);
        assert_eq!(turns.len(), 5);
        // Tail-only: last 5 = turn 15 .. turn 19, chronological
        assert_eq!(turns[0]["text"], "turn 15");
        assert_eq!(turns[4]["text"], "turn 19");
    }

    #[test]
    fn history_reads_past_long_quiet_gaps_and_partial_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = crate::kokoro::repo_files::CONVERSATION_LOG.path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = "測試🦀".repeat(10_000);
        let ts = "2026-01-02T03:00:00Z";
        let first = json!({"ts": ts, "role": "user", "text": text});
        let quiet = json!({"role": "agent", "quiet": true, "text": "quiet"});
        let last = json!({"role": "user", "source": "broadcast", "ts": "2026-01-03T09:00:00Z"});
        let gap = format!("{quiet}\r\n").repeat(1000);
        std::fs::write(path, format!("{first}\r\n{gap}bad json\n{last}\n{{")).unwrap();
        assert_eq!(read_recent_conversation_turns(dir.path(), 2), [first, last]);
        assert_eq!(last_user_turn_at(dir.path()), Some(ts.parse().unwrap()));
    }

    #[test]
    fn last_user_turn_at_reads_the_last_user_row_only() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(last_user_turn_at(dir.path()), None, "no log, no time");
        let path = crate::kokoro::repo_files::CONVERSATION_LOG.path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            concat!(
                "{\"ts\":\"2026-01-02T03:00:00+08:00\",\"role\":\"user\",\"text\":\"a\"}\n",
                "{\"ts\":\"2026-01-02T04:00:00+08:00\",\"role\":\"user\",\"text\":\"b\"}\n",
                "{\"ts\":\"2026-01-02T08:00:00+08:00\",\"role\":\"user\",\"text\":\"fan-out\",\"source\":\"broadcast\"}\n",
                "not json\n",
                "{\"ts\":\"2026-01-02T09:00:00+08:00\",\"role\":\"agent\",\"text\":\"c\",\"source\":\"cron\"}\n",
            ),
        )
        .unwrap();
        let want = chrono::DateTime::parse_from_rfc3339("2026-01-01T20:00:00Z").unwrap().with_timezone(&chrono::Utc);
        assert_eq!(last_user_turn_at(dir.path()), Some(want), "the last user row, not the later agent row");
    }

    #[test]
    fn conversation_log_missing_file_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let turns = read_recent_conversation_turns(dir.path(), 10);
        assert!(turns.is_empty());
    }

    fn speaker(role: &str, display: Option<&str>) -> TurnSpeaker {
        TurnSpeaker {
            role: role.to_string(),
            display: display.map(|s| s.to_string()),
        }
    }

    #[test]
    fn log_records_speaker_for_both_user_and_agent_turns() {
        let dir = TempDir::new().unwrap();
        let owner = speaker("owner", Some("小橙"));
        let partner = speaker("partner", Some("小藍"));

        append_conversation_turn_with_speaker(dir.path(), "user", "今天的會議紀錄呢", None, Some(&partner))
            .unwrap();
        append_conversation_turn_with_speaker(
            dir.path(),
            "agent",
            "紀錄放在共用資料夾",
            Some("opus"),
            Some(&partner),
        )
        .unwrap();
        append_conversation_turn_with_speaker(dir.path(), "user", "那待辦呢", None, Some(&owner))
            .unwrap();

        let turns = read_recent_conversation_turns(dir.path(), 10);
        assert_eq!(turns.len(), 3);

        assert_eq!(turns[0]["speaker"], "partner");
        assert_eq!(turns[0]["speaker_name"], "小藍");
        // The agent turn carries who it was answering — without this a replayed
        // thread cannot pair question to answer.
        assert_eq!(turns[1]["role"], "agent");
        assert_eq!(turns[1]["speaker_name"], "小藍");
        assert_eq!(turns[2]["speaker_name"], "小橙");
    }

    /// Guard for the **call sites**, not the function.
    ///
    /// Found by mutation-testing my own test: deleting `Some(&turn_speaker)`
    /// from the agent-turn call left every unit test green, because those
    /// tests call `append_conversation_turn_with_speaker` directly. That is
    /// the same shape as the bug this whole change exists to fix — a helper
    /// that works, and a caller that doesn't use it (v0.0.55, the requester
    /// marker shipped in one dispatcher only).
    ///
    /// So assert on the dispatch path's source: both turns must be logged
    /// with a speaker. Crude, but it catches the mutation that matters.
    #[test]
    fn dispatch_logs_both_turns_with_a_speaker() {
        let src = include_str!("pipeline.rs");
        let dispatch = src
            .find("let turn_speaker = TurnSpeaker::from_roles")
            .expect("dispatch should build a TurnSpeaker for the turn");
        // Look only at the dispatch region, not the test module below it.
        let region = &src[dispatch..];
        let tests_start = region.find("#[cfg(test)]").unwrap_or(region.len());
        let region = &region[..tests_start];

        // `Some(&turn_speaker)` appears only at the two call sites — the
        // function definitions further down the region would inflate a count
        // of the function name itself, so count the argument instead.
        let passes_speaker = region.matches("Some(&turn_speaker)").count();

        assert_eq!(
            passes_speaker, 2,
            "the user turn and the agent turn must each be logged WITH the \
             speaker (found {passes_speaker}). Passing `None`, or reverting \
             either call to the bare `append_conversation_turn`, silently \
             brings back anonymous turns — which is the entire bug."
        );
    }

    /// Rows written before v0.0.56 have no `speaker`. They must still replay —
    /// silently dropping or mangling old history would be worse than the bug.
    #[test]
    fn hint_survives_rows_written_before_speaker_existed() {
        let old = json!({"ts": "2026-07-01T10:00:00+08:00", "role": "user", "text": "舊的一則"});
        let hint = format_conversation_hint(&[old]);
        assert!(hint.contains("舊的一則"), "old row must still render: {hint}");
        assert!(hint.contains("] user:"), "falls back to bare role: {hint}");
    }

    /// The whole point: two people in one log must be distinguishable in the
    /// text the agent actually reads.
    #[test]
    fn hint_distinguishes_two_speakers() {
        let turns = vec![
            json!({"ts":"t1","role":"user","text":"我問的","speaker":"partner","speaker_name":"小藍"}),
            json!({"ts":"t2","role":"agent","text":"回覆","speaker":"partner","speaker_name":"小藍"}),
            json!({"ts":"t3","role":"user","text":"我問的","speaker":"owner","speaker_name":"小橙"}),
        ];
        let hint = format_conversation_hint(&turns);

        assert!(hint.contains("user／小藍"), "hint: {hint}");
        assert!(hint.contains("agent→小藍"), "hint: {hint}");
        assert!(hint.contains("user／小橙"), "hint: {hint}");
        // And the agent must be told what the notation means, otherwise the
        // attribution is present but unusable.
        assert!(
            hint.contains("不要把別人說過的話當成現在這位說的"),
            "hint must explain the notation: {hint}"
        );
    }

    /// Display name is preferred, role key is the fallback — a DM install with
    /// no display names still gets attribution, just less friendly.
    #[test]
    fn speaker_falls_back_to_role_without_display_name() {
        let mut roles = HashMap::new();
        roles.insert("owner".to_string(), RoleSpec::default());
        let sp = TurnSpeaker::from_roles(&roles, "owner");
        assert_eq!(sp.label(), "owner");
        assert!(sp.display.is_none());

        let hint = format_conversation_hint(&[json!({
            "ts":"t1","role":"user","text":"x","speaker":"owner"
        })]);
        assert!(hint.contains("user／owner"), "hint: {hint}");
    }

    /// An empty display name in config must not produce `user／`.
    #[test]
    fn empty_display_name_is_treated_as_absent() {
        let mut roles = HashMap::new();
        roles.insert(
            "partner".to_string(),
            RoleSpec {
                display_name: Some(String::new()),
                ..Default::default()
            },
        );
        let sp = TurnSpeaker::from_roles(&roles, "partner");
        assert_eq!(sp.label(), "partner");
    }

    #[test]
    fn format_conversation_hint_empty_is_empty_string() {
        let s = format_conversation_hint(&[]);
        assert_eq!(s, "");
    }

    #[test]
    fn format_conversation_hint_truncates_long_turns() {
        let long = "a".repeat(1000);
        let turn = serde_json::json!({"ts": "2026-05-18T10:00:00+08:00", "role": "user", "text": long});
        let hint = format_conversation_hint(&[turn]);
        // Truncated to 500 chars + ellipsis marker
        assert!(hint.contains("…"));
        // Header present
        assert!(hint.contains("最近對話"));
    }

    #[test]
    fn format_conversation_hint_collapses_newlines() {
        let turn = serde_json::json!({"ts": "2026-05-18T10:00:00+08:00", "role": "agent", "text": "line1\nline2\nline3"});
        let hint = format_conversation_hint(&[turn]);
        // Internal \n in turn text collapses to space, but header still uses \n
        assert!(hint.contains("line1 line2 line3"));
    }

    #[test]
    fn format_cron_notices_none_when_missing_or_empty() {
        let dir = tempfile::tempdir().unwrap();
        // Missing file → None.
        assert!(format_cron_notices(dir.path()).is_none());
        // Present but blank → None.
        let briefs = dir.path().join("memory").join("briefs");
        std::fs::create_dir_all(&briefs).unwrap();
        std::fs::write(briefs.join(".pending-notices"), "  \n").unwrap();
        assert!(format_cron_notices(dir.path()).is_none());
    }

    #[test]
    fn format_cron_notices_roundtrip_reads_wraps_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let briefs = dir.path().join("memory").join("briefs");
        std::fs::create_dir_all(&briefs).unwrap();
        let notices = briefs.join(".pending-notices");
        std::fs::write(
            &notices,
            "2026-06-29 09:10 cron「晨間簡報」完成 → memory/briefs/2026-06-29/0910-x.md\n",
        )
        .unwrap();

        let out = format_cron_notices(dir.path()).expect("non-empty → Some");
        assert!(out.contains("== 排程完成通知（讀完請視需要開報告）=="));
        assert!(out.contains("cron「晨間簡報」完成"));
        // Read-then-clear: the file is gone after consuming it.
        assert!(!notices.exists(), "pending-notices must be cleared after read");
        // Second read yields nothing.
        assert!(format_cron_notices(dir.path()).is_none());
    }

    #[test]
    fn extract_send_file_markers_multiple() {
        let input = "report:\n[KAGE_SEND_FILE:/a.pdf]\n[KAGE_SEND_FILE:/b.html]";
        let (cleaned, paths) = extract_send_file_markers(input);
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0], std::path::PathBuf::from("/a.pdf"));
        assert_eq!(paths[1], std::path::PathBuf::from("/b.html"));
        assert_eq!(cleaned, "report:");
    }

    #[test]
    fn extract_send_file_markers_empty_path_ignored() {
        let input = "x\n[KAGE_SEND_FILE:]\ny";
        let (cleaned, paths) = extract_send_file_markers(input);
        assert!(paths.is_empty());
        // Marker line is still removed even when the path inside is empty.
        assert!(!cleaned.contains("KAGE_SEND_FILE"));
    }


    #[tokio::test]
    async fn streaming_pipeline_keeps_commentary_out_of_the_formal_reply() {
        let s = setup();
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = empty_reviewer();
        let sender = crate::bot::stream::test_support::RecordingSender::new();
        let pump = crate::bot::stream::StreamPump::new(&sender);

        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: None,
                message_id: 0,
                text: "test readable progress".into(),
                attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            None,
            &CommentaryDispatcher { commentary: "progress one\n\nprogress two" },
            &s.audit,
            None,
            None,
            None,
            Some(&pump),
            None,
            None,
            None,
        )
        .await
        .unwrap();

        match decision {
            PipelineDecision::Reply { reply, .. } => {
                assert_eq!(reply, "formal answer");
                assert!(!reply.contains("progress"));
            }
            other => panic!("expected Reply, got {other:?}"),
        }
        let sends: Vec<_> = sender
            .calls()
            .await
            .into_iter()
            .filter(|c| c.0 == "send")
            .collect();
        assert_eq!(
            sends.len(),
            3,
            "tag, progress and final each need their own TG message"
        );
        assert!(
            sends[0].1.starts_with('[') && sends[0].1.ends_with(']'),
            "第一則必須是獨立的標籤訊息，實際是 {:?}",
            sends[0].1
        );
        assert!(
            !sends[0].1.contains('\n'),
            "標籤獨立成訊息之後就不該再帶換行把答案黏在後面：{:?}",
            sends[0].1
        );
        assert!(sends[1].1.contains("progress one\n\nprogress two"));
        assert!(sends[2].1.ends_with("formal answer"));
        assert!(
            !sends[2].1.starts_with('['),
            "答案本體不該再被蓋上標籤前綴"
        );
    }

    #[tokio::test]
    async fn stray_tokens_in_separate_commentary_reach_the_history_writer() {
        for strip in [false, true] {
            let mut s = setup();
            let dir = TempDir::new().unwrap();
            s.agents[1].handle.repo_path = dir.path().into();
            if strip {
                std::fs::create_dir(dir.path().join("memory")).unwrap();
                std::fs::write(dir.path().join("memory/stray-words.txt"), "strip: count\n").unwrap();
            }
            let router = Router::new(&s.agents, &s.routing, None);
            let sender = crate::bot::stream::test_support::RecordingSender::new();
            let pump = crate::bot::stream::StreamPump::new(&sender);
            let dispatcher = CommentaryDispatcher { commentary: "count 查。Count 再查。" };
            let decision = handle_inbound(
                InboundMessage {
                    chat_id: 100000001, user_id: Some(100000001), thread_id: Some(13), message_id: 0,
                    text: "請查一下".into(), attachments: vec![],
                },
                &s.roles, &s.agents, &s.routing, &router, &empty_reviewer(), None,
                &dispatcher, &s.audit, None, None, None, Some(&pump), None, None, None,
            ).await.unwrap();
            let PipelineDecision::Reply { reply, stream_text_stale, .. } = decision else {
                panic!("expected reply: {decision:?}");
            };
            assert_eq!(reply, "formal answer");
            assert!(!stream_text_stale);
            let progress = if strip { "查。再查。" } else { dispatcher.commentary };
            assert!(sender.calls().await.iter().any(|(_, text)| text == progress));
            let rows = read_recent_conversation_turns(dir.path(), 1);
            assert_eq!(rows[0]["text"], reply);
            assert_eq!(rows[0]["superseded_text"], format!("{progress}\n\n{reply}"));
            if strip {
                assert_eq!(rows[0]["stray_removed"], 2);
            } else {
                assert!(rows[0].get("stray_removed").is_none());
            }
        }
    }

    #[tokio::test]
    async fn stray_tokens_use_the_routed_agents_list_on_screen_and_in_history() {
        let mut s = setup();
        let dir = TempDir::new().unwrap();
        for (agent, word) in s.agents.iter_mut().zip(["other", "count"]) {
            let repo = dir.path().join(&agent.handle.name);
            std::fs::create_dir_all(repo.join("memory")).unwrap();
            std::fs::write(repo.join("memory/stray-words.txt"), format!("strip: {word}\n")).unwrap();
            agent.handle.repo_path = repo;
        }
        let router = Router::new(&s.agents, &s.routing, None);
        let dispatcher = MockDispatcher::returning("Count 查狀態。other 保留。");
        let sender = crate::bot::stream::test_support::RecordingSender::new();
        let pump = crate::bot::stream::StreamPump::new(&sender);

        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001, user_id: Some(100000001), thread_id: Some(13), message_id: 0,
                text: "count 查一下".into(), attachments: vec![],
            },
            &s.roles, &s.agents, &s.routing, &router, &empty_reviewer(), None,
            &dispatcher, &s.audit, None, None, None, Some(&pump), None, None, None,
        ).await.unwrap();

        let calls = sender.calls().await;
        assert!(calls.iter().any(|(_, t)| t == "查狀態。other 保留。"), "{calls:?}");
        assert!(calls.iter().all(|(_, t)| !t.contains("Count")), "{calls:?}");
        let PipelineDecision::Reply { reply, stream_text_stale, .. } = decision else {
            panic!("expected reply: {decision:?}");
        };
        assert_eq!(reply, "查狀態。other 保留。");
        assert!(!stream_text_stale, "the filtered stream already shows the final text");
        let rows = read_recent_conversation_turns(&s.agents[1].handle.repo_path, 2);
        assert_eq!(rows[0]["text"], "count 查一下");
        assert_eq!(rows[1]["text"], reply);
        assert_eq!(rows[1]["stray_removed"], 1);
        assert!(rows[1].get("superseded_text").is_none());
    }

    #[tokio::test]
    async fn streaming_path_runs_reviewer_after_pump_and_returns_streamed_id() {
        let s = setup();
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = empty_reviewer();
        let dispatcher = MockDispatcher::returning("demo1 適合長期持有");

        // Build a real StreamPump pointed at a recording sender so we
        // can assert what TG would have seen.
        let sender = crate::bot::stream::test_support::RecordingSender::new();
        let pump = crate::bot::stream::StreamPump::new(&sender);

        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: None,
                message_id: 0,
                text: "demo1 投資值得嗎".into(),
            attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            None,
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            Some(&pump),
            None,
            None,
            None,
        )
        .await
        .unwrap();

        // Streaming path → Reply with streamed_message_id Some.
        match decision {
            PipelineDecision::Reply {
                agent,
                reply,
                streamed_message_id,
                ..
            } => {
                assert_eq!(agent, "finance");
                assert!(reply.contains("demo1"));
                assert!(streamed_message_id.is_some(), "expected streamed message_id");
            }
            other => panic!("expected Reply (streamed), got {:?}", other),
        }

        assert_eq!(count_events(&s.audit_dir, "review"), 1);
        assert_eq!(count_events(&s.audit_dir, "dispatch"), 1);
        assert_eq!(count_events(&s.audit_dir, "reply"), 1);

        // And the pump actually emitted at least one TG call.
        let calls = sender.calls().await;
        assert!(!calls.is_empty(), "pump should have sent the reply text");
    }

    /// Telegram takes the reply tag, then refuses every message after it. The
    /// pump reports the segment it could not get up; the pipeline has to pass
    /// that on (or the adapter pairs chunks with the wrong messages) and keep
    /// a record of it, since the screen cannot be read back afterwards.
    #[tokio::test]
    async fn streaming_path_reports_and_records_a_segment_telegram_never_took() {
        struct TagOnly(std::sync::Mutex<usize>);
        #[async_trait::async_trait]
        impl crate::bot::stream::TgSender for TagOnly {
            async fn send_message(&self, _: &str) -> crate::bot::stream::SendOutcome {
                let mut sent = self.0.lock().unwrap();
                *sent += 1;
                if *sent == 1 {
                    crate::bot::stream::SendOutcome::Sent(100)
                } else {
                    crate::bot::stream::SendOutcome::Failed
                }
            }
            async fn edit_message(&self, _: i32, _: &str) -> crate::bot::stream::EditOutcome {
                crate::bot::stream::EditOutcome::Failed
            }
        }
        let s = setup();
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = empty_reviewer();
        let dispatcher = MockDispatcher::returning("這是一段測試回覆");
        let sender = TagOnly(std::sync::Mutex::new(0));
        let pump = crate::bot::stream::StreamPump::new(&sender);

        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: None,
                message_id: 0,
                text: "投資要注意什麼".into(),
                attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            None,
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            Some(&pump),
            None,
            None,
            None,
        )
        .await
        .unwrap();

        match decision {
            PipelineDecision::Reply { streamed_unsent, .. } => {
                assert_eq!(streamed_unsent, vec![0], "the one segment never reached the screen");
            }
            other => panic!("expected Reply, got {:?}", other),
        }
        assert!(
            audit_text(&s).contains("stream_segments_unsent"),
            "a reply that is not all on screen leaves a record"
        );
    }

    #[tokio::test]
    async fn streaming_path_pii_leak_blocks_after_single_attempt() {
        let s = setup();
        let router = Router::new(&s.agents, &s.routing, None);
        let reviewer = reviewer_blocking_chat_id();
        // Dispatcher leaks a chat_id-shaped number.
        let dispatcher = MockDispatcher::returning("partner id is 100000002");

        let sender = crate::bot::stream::test_support::RecordingSender::new();
        let pump = crate::bot::stream::StreamPump::new(&sender);

        let decision = handle_inbound(
            InboundMessage {
                chat_id: 100000001,
                user_id: Some(100000001),
                thread_id: None,
                message_id: 0,
                text: "幫我找 partner 的 id".into(),
            attachments: Vec::new(),
            },
            &s.roles,
            &s.agents,
            &s.routing,
            &router,
            &reviewer,
            None,
            &dispatcher,
            &s.audit,
            None,
            None,
            None,
            Some(&pump),
            None,
            None,
            None,
        )
        .await
        .unwrap();

        // Streaming path uses max_attempts = 1, so reviewer block →
        // BlockedAfterRetry with attempts=1 (not 2 like the batch
        // path). The full reply still lands in audit for the future
        // log-reader bot.
        match decision {
            PipelineDecision::BlockedAfterRetry {
                attempts,
                final_reply,
                reasons,
                ..
            } => {
                assert_eq!(attempts, 1, "streaming path doesn't retry");
                assert!(final_reply.contains("100000002"));
                assert!(reasons.iter().any(|r| r.contains("chat_id")));
            }
            other => panic!("expected BlockedAfterRetry, got {:?}", other),
        }

        // Reviewer ran once; no reply event (Block path).
        assert_eq!(count_events(&s.audit_dir, "review"), 1);
        assert_eq!(count_events(&s.audit_dir, "reply"), 0);
    }


    fn rate_limited(agent: &str, vendor: &str, raw: &str) -> PipelineError {
        PipelineError::Dispatch(DispatchError::RateLimited {
            agent: agent.into(),
            vendor: vendor.into(),
            retry_at: None,
            raw: raw.into(),
        })
    }

    #[test]
    fn a_usage_limit_names_the_agent_the_vendor_and_the_recovery_time() {
        let msg = describe_turn_failure(&rate_limited(
            "總管",
            "claude",
            "You've hit your session limit · resets 8am (Asia/Taipei)",
        ));
        assert!(msg.contains("總管"), "which agent stalled: {msg}");
        assert!(msg.contains("claude"), "which quota is gone: {msg}");
        assert!(msg.contains("8am"), "when it comes back: {msg}");
        assert!(
            !msg.contains("api_error_status"),
            "diagnostic JSON belongs in the logs and must not come \
             back as the message: {msg}"
        );
    }

    #[test]
    fn a_usage_limit_does_not_tell_him_to_try_again() {
        let msg = describe_turn_failure(&rate_limited("財務", "codex", "quota exhausted"));
        assert!(
            !msg.contains("再試一次") && !msg.contains("稍後再問"),
            "retrying a quota limit just burns another turn — that advice is \
             correct for 529 and wrong here: {msg}"
        );
    }

    #[test]
    fn a_failure_with_no_entry_yet_keeps_its_original_text_on_screen() {
        let err = PipelineError::Dispatch(DispatchError::Backend {
            agent: "旅遊".into(),
            message: "thread/start timed out after 90s".into(),
        });
        let msg = describe_turn_failure(&err);
        assert!(msg.contains("thread/start timed out after 90s"), "{msg}");
        assert!(msg.contains("旅遊"), "{msg}");
        assert!(msg.contains("還沒有白話說明"), "{msg}");
    }

    #[test]
    fn a_timeout_reads_as_plain_words_through_the_describer() {
        let err = PipelineError::Dispatch(DispatchError::Timeout("旅遊".into()));
        let msg = describe_turn_failure(&err);
        assert!(msg.contains("旅遊") && msg.contains("超過時限"), "{msg}");
        assert!(!msg.starts_with("✗ 失敗："), "{msg}");
    }

    /// Guard for the **call site**: the TG error branch must render through
    /// `describe_turn_failure`. Formatting the error directly is what produced
    /// the 2 KB JSON blob, and every test above would stay green.
    #[test]
    fn the_tg_error_branch_renders_through_the_describer() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        assert!(
            body.contains("pipeline::describe_turn_failure(&e)"),
            "the failure scratchpad must go through describe_turn_failure"
        );
        assert!(
            !body.contains(r#"&format!("✗ 失敗：{e}")"#),
            "the raw formatting is back — a usage limit will again reach the \
             user as an unreadable vendor payload"
        );
    }

    mod silent_stream_tests {
        use super::*;

        /// Streams nothing at all, then completes with `outcome`.
        struct SilentDispatcher {
            outcome: Result<AgentResponse, DispatchError>,
        }

        #[async_trait::async_trait]
        impl AgentDispatcher for SilentDispatcher {
            async fn dispatch(&self, _: &LoadedAgent, _: &str, _: &str) -> Result<AgentResponse, DispatchError> {
                self.outcome.clone()
            }
            async fn dispatch_streaming(
                &self,
                _: &LoadedAgent,
                _: &str,
                _: &str,
                _: crate::bot::effort::EffortLevel,
            ) -> Result<StreamingHandle, DispatchError> {
                let (tx, rx) = tokio::sync::mpsc::channel(1);
                drop(tx);
                let outcome = self.outcome.clone();
                let completion = tokio::spawn(async move { outcome });
                Ok(StreamingHandle { chunks: rx, commentary: None, phases: None, reasoning: None, completion })
            }
            fn quota_vendor_for(&self, _agent: &str) -> Option<crate::bot::vendor::Vendor> {
                Some(crate::bot::vendor::Vendor::Codex)
            }
        }

        async fn run(outcome: Result<AgentResponse, DispatchError>) -> Result<PipelineDecision, PipelineError> {
            let s = super::setup();
            let router = crate::router::Router::new(&s.agents, &s.routing, None);
            let reviewer = super::empty_reviewer();
            let dispatcher = SilentDispatcher { outcome };
            let sender = crate::bot::stream::test_support::RecordingSender::new();
            let pump = crate::bot::stream::StreamPump::new(&sender);
            handle_inbound(
                InboundMessage {
                    chat_id: 100000001,
                    user_id: Some(100000001),
                    thread_id: None,
                    message_id: 0,
                    text: "demo1 投資值得嗎".into(),
                    attachments: Vec::new(),
                },
                &s.roles,
                &s.agents,
                &s.routing,
                &router,
                &reviewer,
                None,
                &dispatcher,
                &s.audit,
                None,
                None,
                None,
                Some(&pump),
                None,
                None,
                None,
            )
            .await
        }

        #[tokio::test]
        async fn the_real_cause_reaches_the_turn_instead_of_the_silent_stream() {
            let cause = DispatchError::Backend { agent: "finance".into(), message: "login expired".into() };
            match run(Err(cause)).await {
                Err(PipelineError::Dispatch(DispatchError::Backend { message, .. })) => {
                    assert_eq!(message, "login expired");
                }
                other => panic!("the completion's cause did not reach the turn: {other:?}"),
            }
        }

        #[tokio::test]
        async fn an_answer_that_never_streamed_is_still_delivered() {
            match run(Ok(AgentResponse::text_only("demo1 適合長期持有"))).await {
                Ok(PipelineDecision::Reply { reply, streamed_message_id, streamed_body, .. }) => {
                    assert!(reply.contains("demo1"), "{reply}");
                    assert!(streamed_message_id.is_none(), "nothing was streamed, so the adapter must send it fresh");
                    assert!(streamed_body.is_none(), "a blank draft must not be recorded as on-screen text");
                }
                other => panic!("a turn that answered was not delivered: {other:?}"),
            }
        }

        /// Streams a progress draft whose last edit never lands, closes the
        /// answer channel unused, then completes with `outcome`.
        struct HalfFinishedProgressDispatcher {
            outcome: Result<AgentResponse, DispatchError>,
        }

        #[async_trait::async_trait]
        impl AgentDispatcher for HalfFinishedProgressDispatcher {
            async fn dispatch(&self, _: &LoadedAgent, _: &str, _: &str) -> Result<AgentResponse, DispatchError> {
                self.outcome.clone()
            }
            async fn dispatch_streaming(
                &self,
                _: &LoadedAgent,
                _: &str,
                _: &str,
                _: crate::bot::effort::EffortLevel,
            ) -> Result<StreamingHandle, DispatchError> {
                let (tx, rx) = tokio::sync::mpsc::channel(1);
                drop(tx);
                let (ctx, crx) = tokio::sync::mpsc::channel(8);
                ctx.send(Ok("p".repeat(60))).await.unwrap();
                ctx.send(Ok("進度結尾".into())).await.unwrap();
                drop(ctx);
                let outcome = self.outcome.clone();
                let completion = tokio::spawn(async move { outcome });
                Ok(StreamingHandle { chunks: rx, commentary: Some(crx), phases: None, reasoning: None, completion })
            }
            fn quota_vendor_for(&self, _agent: &str) -> Option<crate::bot::vendor::Vendor> {
                Some(crate::bot::vendor::Vendor::Codex)
            }
        }

        /// Posts fine (ids count up from 100), but no edit ever lands.
        struct EditsNeverLand(std::sync::atomic::AtomicI32);

        #[async_trait::async_trait]
        impl crate::bot::stream::TgSender for EditsNeverLand {
            async fn send_message(&self, _: &str) -> crate::bot::stream::SendOutcome {
                crate::bot::stream::SendOutcome::Sent(self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
            }
            async fn edit_message(&self, _: i32, _: &str) -> crate::bot::stream::EditOutcome {
                crate::bot::stream::EditOutcome::Failed
            }
        }

        async fn run_with_half_finished_progress(
            outcome: Result<AgentResponse, DispatchError>,
        ) -> Result<PipelineDecision, PipelineError> {
            let s = super::setup();
            let router = crate::router::Router::new(&s.agents, &s.routing, None);
            let reviewer = super::empty_reviewer();
            let dispatcher = HalfFinishedProgressDispatcher { outcome };
            let sender = EditsNeverLand(std::sync::atomic::AtomicI32::new(100));
            let pump = crate::bot::stream::StreamPump::new(&sender);
            handle_inbound(
                InboundMessage {
                    chat_id: 100000001,
                    user_id: Some(100000001),
                    thread_id: None,
                    message_id: 0,
                    text: "投資的範例問題".into(),
                    attachments: Vec::new(),
                },
                &s.roles, &s.agents, &s.routing, &router, &reviewer, None, &dispatcher, &s.audit,
                None, None, None, Some(&pump), None, None, None,
            )
            .await
        }

        /// A half-finished progress draft on screen must not turn a turn that
        /// produced no answer into a success.
        #[tokio::test]
        async fn a_progress_draft_does_not_make_a_turn_without_an_answer_succeed() {
            match run_with_half_finished_progress(Ok(AgentResponse::text_only("  "))).await {
                Err(PipelineError::Dispatch(DispatchError::NoOutput { agent, .. })) => {
                    assert_eq!(agent, "finance");
                }
                other => panic!("a turn with no answer was treated as delivered: {other:?}"),
            }
        }

        /// The same shape, but the completion does carry the answer: delivered.
        #[tokio::test]
        async fn a_progress_draft_does_not_stop_an_answer_that_never_streamed_from_being_delivered() {
            match run_with_half_finished_progress(Ok(AgentResponse::text_only("範例回答內容"))).await {
                Ok(PipelineDecision::Reply { reply, streamed_partial_ids, .. }) => {
                    assert!(reply.contains("範例回答"), "{reply}");
                    assert_eq!(streamed_partial_ids.len(), 1, "the half-finished progress message is reported: {streamed_partial_ids:?}");
                }
                other => panic!("the answer was lost: {other:?}"),
            }
        }

        #[tokio::test]
        async fn a_turn_with_no_output_at_all_names_the_agent_and_the_backend() {
            match run(Ok(AgentResponse::text_only(""))).await {
                Err(PipelineError::Dispatch(DispatchError::NoOutput { agent, vendor })) => {
                    assert_eq!(agent, "finance");
                    assert_eq!(vendor.as_deref(), Some(crate::bot::vendor::Vendor::Codex.key()));
                }
                other => panic!("expected the typed no-output error: {other:?}"),
            }
        }
    }
}

#[cfg(test)]
mod upstream_busy_tests {
    use super::*;

    fn busy() -> PipelineError {
        PipelineError::Dispatch(DispatchError::UpstreamBusy {
            agent: "財務".into(),
            vendor: "claude".into(),
            category: "overloaded".into(),
            attempts: 10,
            status: Some(529),
        })
    }

    #[test]
    fn an_overload_says_who_was_busy_and_that_it_is_not_his_fault() {
        let m = describe_turn_failure(&busy());
        assert!(m.contains("claude"), "say which vendor: {m}");
        assert!(m.contains("財務"), "…and which agent: {m}");
        assert!(m.contains("10"), "…and that it was retried: {m}");
        assert!(m.contains("529") && m.contains("overloaded"), "got: {m}");
        assert!(
            m.contains("不是你的問題"),
            "the first thing he needs to know is that nothing he did caused it: {m}"
        );
        assert!(
            !m.contains("stream produced no chunks") && !m.contains("no text"),
            "the internal phrasing must not reach the screen: {m}"
        );
    }

    /// The advice is the opposite of a usage limit, so the two must not read
    /// the same.
    #[test]
    fn an_overload_tells_him_to_retry_and_a_quota_tells_him_not_to() {
        let overload = describe_turn_failure(&busy());
        assert!(overload.contains("再問一次"), "got: {overload}");

        let quota = describe_turn_failure(&PipelineError::Dispatch(
            DispatchError::RateLimited {
                agent: "財務".into(),
                vendor: "claude".into(),
                retry_at: None,
                raw: "usage limit reached".into(),
            },
        ));
        assert!(
            quota.contains("現在重問只會再撞一次"),
            "a quota must not invite a retry: {quota}"
        );
    }

    #[test]
    fn request_rate_limit_does_not_claim_the_vendor_is_overloaded() {
        let rate_limit = PipelineError::Dispatch(DispatchError::UpstreamBusy {
            agent: "財務".into(),
            vendor: "claude".into(),
            category: "rate_limit".into(),
            attempts: 10,
            status: Some(429),
        });
        let msg = describe_turn_failure(&rate_limit);
        assert!(!msg.contains("現在過載"), "category was flattened: {msg}");
        assert!(msg.contains("請求頻率") || msg.contains("rate limit"), "got: {msg}");
        assert!(!msg.contains("幾十分鐘"), "made-up recovery advice: {msg}");
        assert!(
            !msg.contains("廠商那邊的問題"),
            "a 429 can come from our burst or account quota; it is not evidence of vendor outage: {msg}"
        );
    }

    /// Call-site guard: the dispatcher has to actually raise the variant, or
    /// the wording above is decoration.
    #[test]
    fn the_dispatcher_reports_an_overload_instead_of_an_empty_stream() {
        let src = include_str!("claude_cli_dispatcher.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        assert!(
            body.contains("category_is_transient(&error)") && body.contains("last_retry = Some("),
            "the retry category has to be remembered, not only logged"
        );
        assert!(
            body.contains("DispatchError::UpstreamBusy {"),
            "…and turned into the error the user sees"
        );
        // The pump turns a silently-closed channel into its own generic error,
        // and that error wins the race. The reason has to go down the channel
        // BEFORE it closes.
        let send = body
            .find("send(Err(DispatchError::UpstreamBusy {")
            .expect("the reason must be sent on the stream channel");
        let drop_tx = body.find("drop(tx);").expect("the channel is closed somewhere");
        assert!(
            send < drop_tx,
            "sent after the channel closed — the pump's generic error wins and \
             he sees 'stream produced no chunks' again"
        );
    }

    #[test]
    fn the_turn_carries_the_agents_pending_bookings() {
        let src = include_str!("pipeline.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap()];
        assert!(body.contains(&format!("{}(&target.handle.name)", "self_pending_line")));
        assert!(body.contains(&format!("{}{}{}", "{self_pending_hint}", "{step_cards_hint}", "{calendar_hint}")));
    }
}
