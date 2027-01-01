//! Telegram bot integration.
//!
//! Sub-modules:
//! - [`role_resolver`] — chat_id → role name lookup using `config.roles`
//! - [`dispatcher`] — `AgentDispatcher` trait (LLM call) + `MockDispatcher`
//! - [`pipeline`] — `handle_inbound()` end-to-end pipeline (testable, no teloxide)
//! - [`teloxide_runner`] — thin adapter that bridges teloxide updates to the
//!   pipeline. Untested at unit-test level (needs a live bot token); covered
//!   by R15 smoke test.

#![allow(dead_code)]

/// Owner controls for runtime settings and administrative actions.
pub mod admin;
/// Post-processing of agent responses before delivery.
pub mod agent_reply;
/// Descriptions of peer agents and their responsibilities for the prompt.
pub mod agent_topology;
/// Telegram buttons for reviewing pending tool requests.
pub mod approval;
/// Inspection of failures from broadcast deliveries.
pub mod broadcast_errors;
/// Reply processing shared by broadcast recipients.
pub mod broadcast_reply;
pub mod commands;
pub mod guide;
/// Attachment selection for files referenced in a reply.
pub mod mentioned_files;
/// Persistent queue for retrying unsuccessful Telegram deliveries.
pub mod tg_outbox;
/// Rate limiting for outbound Telegram operations.
pub mod tg_quota;
/// Rendering of Markdown as Telegram-compatible HTML.
pub mod tg_render;
pub mod tg_sender;
/// Claude Code subprocess dispatch and response handling.
pub mod claude_cli_dispatcher;
pub mod cli_version;
/// Parsing of streamed JSON events from Claude Code.
pub mod claude_stream;
/// Persistent JSON-RPC transport for Codex over standard I/O.
pub mod codex_app_server;
pub mod codex_cli_dispatcher;
/// Requests routed to another agent and their returned answers.
pub mod cross_agent;
pub mod relay_tasks;
pub mod relay_delivery;
/// Cleanup of streamed drafts after the integrated answer arrives.
pub mod superseded_draft;
pub mod discover;
pub mod dispatcher;
pub mod dispatcher_router;
/// Reasoning effort levels shared by model dispatchers.
pub mod effort;
/// User-facing explanations of turn failures.
pub mod failure_text;
pub mod forum;
/// Requests from an agent to schedule its own follow-up turn.
pub mod self_schedule;
pub mod job_limit;
/// Model capability preferences for scheduled turns.
pub mod job_tier;
pub mod job_proposal;
/// Human-readable summaries of scheduled jobs.
pub mod joblist_view;
/// Model discovery from provider services.
pub mod model_live;
/// Provider quota snapshots for reply annotations.
pub mod quota;
/// Actions an agent may not take on its own: merging a pull request, pushing to a protected branch.
pub mod merge_lock;
/// A pull request merged by a card the owner presses.
pub mod merge_request;
/// Provider capabilities and selection rules for dispatchers.
pub mod vendor;
/// Execution of provider CLI update plans.
pub mod vendor_update;
/// Frames and soundtrack taken from a video an agent is about to read.
pub mod video_digest;
/// Conversion of incoming audio and spoken replies.
pub mod voice;
pub(crate) mod stray_tokens;
/// Incremental delivery and editing of replies on Telegram.
pub mod stream;
/// Gemini CLI subprocess dispatch and response handling.
pub mod gemini_cli_dispatcher;
/// Active turn tracking for live status queries.
pub mod in_flight;
/// Persistent records of unfinished turns for restart recovery.
pub mod inflight_journal;
/// Delivery of selected mail summaries to Telegram.
pub mod mail_digest;
/// Collection of multiple messages for a single turn.
pub mod multimsg;
/// Pagination of job summaries to fit Telegram messages.
pub mod joblist_pager;
/// Files on an inbound message: which are fetched, and what is said about the rest.
pub mod inbound_media;
/// Collection of Telegram album items into one request.
pub mod media_group;
/// Quick actions configured for the current agent.
pub mod menu;
pub mod memory_diff;
/// Rendering of role references as Telegram mentions.
pub mod mention;
/// Detection of incoming mentions for message routing.
pub mod mention_detect;
/// Persistence of model choices made through Telegram controls.
pub mod model_admin;
pub mod model_auth;
/// Controls for selecting the routing model.
pub mod router_admin;
/// Mapping of capability tiers to provider models.
pub mod model_catalog;
/// Final text preparation before Telegram delivery.
pub mod outbound;
pub mod pending;
/// Per-speaker response preferences in the turn context.
pub mod person_notes;
pub mod midway;
/// Incremental storage of turn output for recovery.
pub mod partial_output;
/// Termination of a timed-out dispatcher and its child processes.
pub mod proc_tree;
/// Path and role checks for tool approval requests.
pub mod permissions;
pub mod rename_agent;
/// Storage of condensed conversation history.
pub mod rolling_summary;
/// Shared instructions included in each turn.
pub mod rules_sync;
/// Updates to summaries as conversation history changes.
pub mod rolling_summary_regen;
pub mod pipeline;
/// Tracking of message progress independently of the delivery transport.
pub mod progress;
pub mod queue;
/// Queueing of incoming work during a service restart.
pub mod restart_gate;
/// Recognition of replies that recommend another agent.
pub mod redirect_detect;
pub mod role_resolver;
/// Exchanges between an agent and its reply reviewer.
pub mod review_conversation;
/// Per-agent controls for enabling reply review.
pub mod reviewer_switch;
/// Progress notes displayed in a single editable Telegram message.
pub mod scratchpad;
mod turn_status;
/// Delivery for work without a single inbound message to reply to.
pub mod sessionless;
/// Construction of shared context for starting or resuming a session.
pub mod startup_context;
pub mod step_cards;
pub mod state;
pub mod teloxide_runner;
/// Dispatch for temporary forum topics.
pub mod topic_dispatcher;
/// Owner lookup of turn history by tracking number.
pub mod trace_cmd;
pub mod ui_check;
/// Handoff of a redirected request to a different agent.
pub mod xfer;

pub use claude_cli_dispatcher::ClaudeCliDispatcher;
pub use codex_cli_dispatcher::{CodexCliDispatcher, SandboxMode};
pub use admin::{
    parse_dev_command, parse_effort_command, parse_restart_command, EffortCallback,
    EffortCommand, EffortOverrides,
};
pub use approval::{
    approval_prompt, decision_note, ApprovalCallback, ApprovalGate, ApprovalPool,
    DefaultApprovalGate,
};
pub use dispatcher::{AgentDispatcher, AgentResponse, DispatchError, DispatchObserver, MockDispatcher, SessionState};
pub use dispatcher_router::DispatcherRouter;
pub use effort::EffortLevel;
pub use gemini_cli_dispatcher::GeminiCliDispatcher;
pub use forum::{
    close_topic, create_topic, delete_topic, rename_topic, reopen_topic, ForumError,
};
pub use pipeline::{handle_inbound, InboundMessage, PipelineDecision, PipelineError};
pub use role_resolver::{is_registered_user, resolve_role, RoleResolution};
pub use teloxide_runner::{run_teloxide, BotServices};
pub use topic_dispatcher::{
    dispatch_topic_inbound, synthesize_topic_agent, TopicDispatchError, TopicDispatchOutcome,
};

pub mod turn_control;
pub mod usage_limit;

pub mod member_admin;

pub(crate) mod prompt_refresh;

pub(crate) mod action_cards;

pub(crate) mod agent_turn;
