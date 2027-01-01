//! Live subprocess test — actually spawns `claude --bare --print` once.
//!
//! Skipped unless `KAGE_LIVE_CLAUDE=1` because (a) it needs `claude` on PATH,
//! (b) it consumes one subscription turn, (c) it takes ~5-30s. Not part of CI.
//!
//! Run with:
//!   $env:KAGE_LIVE_CLAUDE = "1"
//!   cargo test --test live_claude_dispatch -- --nocapture --include-ignored

use std::fs;
use std::path::PathBuf;

use kage::agents::{AgentHandle, LoadedAgent};
use kage::bot::{AgentDispatcher, ClaudeCliDispatcher};
use kage::config::BoundarySpec;
use tempfile::TempDir;

fn enabled() -> bool {
    std::env::var("KAGE_LIVE_CLAUDE").as_deref() == Ok("1")
}

#[tokio::test]
#[ignore = "live subprocess — set KAGE_LIVE_CLAUDE=1 to run"]
async fn claude_cli_round_trip() {
    if !enabled() {
        eprintln!("KAGE_LIVE_CLAUDE != 1, skipping");
        return;
    }

    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("TLDR.md"), "test agent for kage smoke").unwrap();
    fs::write(
        dir.path().join("SUMMARY.md"),
        "Reply with exactly the word OK and nothing else.",
    )
    .unwrap();

    let agent = LoadedAgent {
        handle: AgentHandle {
            name: "smoke".into(),
            repo_path: dir.path().to_path_buf(),
        },
        boundary: BoundarySpec::default(),
        persistent_session: false,
        routing: Default::default(),
        thread_id: 0,
    };

    let dispatcher = ClaudeCliDispatcher::new();
    let response = dispatcher
        .dispatch(&agent, "owner", "Say OK")
        .await
        .expect("claude dispatch should succeed");

    eprintln!("claude reply: {:?}", response.text);
    assert!(!response.text.is_empty(), "reply was empty");
    let _ = PathBuf::from(""); // silence unused import warn variants
}
