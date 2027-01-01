//! Append-only JSONL event log.
//!
//! All inbound, route, dispatch, tool_call, cross_domain, reply, review,
//! anomaly events go through [`writer::FileAuditWriter`]. The on-disk format
//! is one JSONL file per UTC day under `<audit_dir>/raw/YYYY-MM-DD.jsonl`.
//!
//! **Retention policy (5/12 directive)**: forever, no auto-rotation, no auto
//! gzip. The only delete path is [`retention::wipe_raw`] gated by an explicit
//! confirmation token — invoked by `/admin → 清理 audit` (R14) after a TG
//! double-confirm prompt.
//!
//! Sub-modules:
//! - [`writer`] — thread-safe append + `AuditEvent` schema
//! - [`summary`] — read-only daily count by type + agent
//! - [`retention`] — gated wipe (explicit confirmation required)

#![allow(dead_code)]

pub mod retention;
pub mod summary;
pub mod writer;

pub use retention::{wipe_raw, WipeConfirm, WipeError};
pub use summary::{summarize_day, DaySummary};
pub use writer::{AuditEvent, AuditSink, FileAuditWriter};

/// Event categories tracked.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventType {
    /// Inbound message arrived.
    Inbound,
    /// Router decision recorded.
    Route,
    /// Agent invocation dispatched.
    Dispatch,
    /// Agent called a tool.
    ToolCall,
    /// Cross-domain memory request.
    CrossDomain,
    /// Reply sent to Telegram.
    Reply,
    /// Reviewer verdict recorded.
    Review,
    /// Anomaly (boundary leak, PII detected, etc.).
    Anomaly,
    /// Daemon startup.
    Startup,
    /// Daemon shutdown.
    Shutdown,
    /// Telegram slash command received (logged before any handler branch).
    Command,
    /// One model turn's token / cost / duration (PR-G, see [`crate::usage`]).
    Usage,
    /// One proactive follow-up sweep, including sweeps with no changes.
    ProactiveSweep,
}
