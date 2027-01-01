//! kage — multi-agent Telegram bot framework
//!
//! Pure framework. Zero user data. All user-specific content (chat IDs,
//! agent definitions, memory) lives in `$KAGE_V3_DATA_DIR` (gitignored).
//!
//! Module overview:
//! - [`config`] — YAML config loader (roles, agents, routing, etc.)
//! - [`agents`] — agent loader (reads agent repos from data dir)
//! - [`kokoro`] — memory layer (4-layer reader/writer, frontmatter, consolidation)
//! - [`router`] — message routing (explicit / keyword / Codex LLM classifier)
//! - [`reviewer`] — outbound reply review (PII / boundary / taboo scanners)
//! - [`audit`] — append-only JSONL event log + retention
//! - [`hooks`] — lifecycle hooks (Stop / idle)
//! - [`tools`] — agent-callable MCP tools (cross_domain_request)
//! - [`topics`] — ephemeral topic storage (active registry / notes / archive)
//! - [`bot`] — TG inbound pipeline + teloxide adapter
//! - [`admin`] — Telegram `/admin` inline-keyboard command handlers
//! - [`meta`] — scaffolder (auto-create new agent)
//! - [`permissions`] — per-agent + per-vendor tool-call permission store
//! - [`eval`] — R26 agent eval harness (golden prompts under `<agent>/evals/*.yaml`)
//! - [`skills`] — R25 skill registry (shared building-blocks under `<data_dir>/skills/`)

#![warn(clippy::all)]
#![warn(missing_docs)]

pub mod agents;
pub mod audit;
pub mod bot;
/// Calendar synchronization and event operations for configured calendars.
pub mod calendar;
pub mod config;
/// Scheduling, persistence and execution of recurring and one-off jobs.
pub mod cron;
/// Checks that guard the transition to a new service build.
pub mod deploy;
/// Development agent configuration and self-repair workflows.
pub mod dev_agent;
pub mod eval;
/// Lifecycle actions for idle and completed turns.
pub mod hooks;
pub mod http;
/// Tool-free calls that judge text: the one entry and the list format.
pub mod judge;
/// Layered memory storage, retrieval and consolidation.
pub mod kokoro;
/// Log writer that masks Telegram bot tokens before writing records.
pub mod log_redact;
/// Gmail access and message selection for mail digests.
pub mod mail;
/// Search over an agent's own memory repository, with optional offline vectors.
pub mod memsearch;
/// Agent scaffolding for administrative setup.
pub mod meta;
/// Pages that open inside Telegram and report back (local service).
pub mod miniapp;
/// Tool access decisions scoped to an agent and a model provider.
pub mod permissions;
pub mod proactive;
/// Installation and lookup of the shared report template.
pub mod reports;
pub mod reviewer;
pub mod router;
pub mod skills;
/// Telegram notifications for service startup and recovery.
pub mod startup_notify;
pub mod tools;
/// Temporary forum topic registration, notes and archival.
pub mod topics;
/// Turn identifiers for correlating logs, transcripts and audit records.
pub mod trace;
/// Per-turn records of model usage.
pub mod usage;
pub mod voice_call;

pub const VERSION: &str = env!("KAGE_VERSION");

pub const VERSION_ROOT: &str = env!("KAGE_VERSION_ROOT");

/// `a == b` usable in a `const` item (`str::eq` is not const).
pub const fn const_str_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

const _: () = assert!(
    const_str_eq(VERSION_ROOT, env!("CARGO_MANIFEST_DIR")),
    "KAGE_VERSION 是另一個資料夾的 build.rs 算的（共用 CARGO_TARGET_DIR 的快取沒重跑）——在這份 checkout `touch build.rs` 後重編"
);

#[cfg(test)]
mod version_root_tests {
    use super::const_str_eq;

    #[test]
    fn const_str_eq_compares_every_byte_and_the_length() {
        assert!(const_str_eq("", ""));
        assert!(const_str_eq("/a/kage", "/a/kage"));
        assert!(!const_str_eq("/a/kage", "/a/kagf"), "最後一個字不同");
        assert!(!const_str_eq("/b/kage", "/a/kage"), "第一個字不同");
        assert!(!const_str_eq("/a/kage", "/a/kage/.worktrees/x"), "前綴相同、長度不同");
        assert!(!const_str_eq("/a/kage/.worktrees/x", "/a/kage"));
    }

    /// build.rs 必須真的記下自己的 root，且 lib 必須真的拿它跟 CARGO_MANIFEST_DIR 比。
    #[test]
    fn build_rs_records_its_root_and_the_lib_asserts_on_it() {
        let build = include_str!("../build.rs");
        let emit = ["cargo:rustc-env=", "KAGE_VERSION_ROOT"].concat();
        assert!(build.contains(&emit), "build.rs 沒輸出 KAGE_VERSION_ROOT");
        let lib = include_str!("lib.rs");
        let body = &lib[..lib.find("#[cfg(test)]\nmod version_root_tests").unwrap_or(lib.len())];
        let guard = ["const_str_eq(VERSION_ROOT, ", "env!(\"CARGO_MANIFEST_DIR\"))"].concat();
        assert!(body.contains(&guard), "編譯期斷言不見了——跨資料夾的版號快取會再次上線");
        let at = body.find(&guard).unwrap();
        assert!(
            body[..at].trim_end().ends_with("assert!("),
            "比對結果必須餵給 assert!（不是算完丟掉）"
        );
    }

    #[test]
    fn this_build_is_from_this_checkout() {
        assert_eq!(super::VERSION_ROOT, env!("CARGO_MANIFEST_DIR"));
    }
}
