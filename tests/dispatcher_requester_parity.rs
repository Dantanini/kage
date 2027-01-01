
use std::collections::HashMap;

use kage::bot::startup_context::{build_requester_line, REQUESTER_MARKER};
use kage::config::RoleSpec;

fn roles() -> HashMap<String, RoleSpec> {
    let mut m = HashMap::new();
    m.insert(
        "owner".to_string(),
        RoleSpec {
            display_name: Some("小橙".to_string()),
            full_access: true,
            ..Default::default()
        },
    );
    m.insert(
        "partner".to_string(),
        RoleSpec {
            display_name: Some("小藍".to_string()),
            ..Default::default()
        },
    );
    m
}

/// The shared builder resolves display names for both roles. If this breaks,
/// every dispatcher below is also wrong — check here first.
#[test]
fn shared_builder_resolves_display_names() {
    let r = roles();
    let owner = build_requester_line(&r, "owner");
    let partner = build_requester_line(&r, "partner");

    assert!(owner.contains("小橙"), "owner line: {owner}");
    assert!(partner.contains("小藍"), "partner line: {partner}");
    assert_ne!(
        owner, partner,
        "owner and partner must produce distinguishable markers — that is the \
         entire point of the mechanism"
    );
}

/// Every dispatcher's turn text must carry the marker. The two prompt-building
/// dispatchers expose a pure builder, so they are asserted directly; the two
/// that shell out are asserted through the same shared function they call,
/// plus the source-level check below that they call it at all.
#[test]
fn codex_cli_combined_prompt_carries_requester() {
    let dir = tempfile::TempDir::new().unwrap();
    let prompt = kage::bot::codex_cli_dispatcher::CodexCliDispatcher::new()
        .with_roles(roles())
        .build_combined_prompt_for_test(dir.path(), "partner", "小綠隊今天吃了什麼");

    assert!(
        prompt.contains(REQUESTER_MARKER),
        "codex-cli prompt is missing the requester marker:\n{prompt}"
    );
    assert!(
        prompt.contains("小藍"),
        "codex-cli prompt should name the speaker:\n{prompt}"
    );
}

/// Source-level guard for the two dispatchers whose turn text is only
/// assembled inside an async `spawn` path (claude pipes it to stdin, codex
/// app-server hands it to the JSON-RPC session), which a unit test cannot
/// reach without launching a real subprocess.
///
/// Asserting on source is deliberately crude, but it is the property that
/// actually regressed twice: *the dispatcher does not call the shared
/// builder at all*. A mutation that deletes the call fails here.
#[test]
fn claude_and_app_server_call_the_shared_builder() {
    for (file, src) in [
        (
            "claude_cli_dispatcher.rs",
            include_str!("../src/bot/claude_cli_dispatcher.rs"),
        ),
        (
            "codex_app_server.rs",
            include_str!("../src/bot/codex_app_server.rs"),
        ),
    ] {
        assert!(
            src.contains("build_requester_line"),
            "{file} no longer calls build_requester_line — the per-turn \
             requester marker must be preserved for every vendor"
        );
    }
}

#[test]
fn claude_puts_requester_in_message_not_system_prompt() {
    let src = include_str!("../src/bot/claude_cli_dispatcher.rs");

    let turn_input = src
        .find("let turn_input")
        .expect("claude should build a `turn_input` that wraps the user text");
    let builder_call = src
        .find("build_requester_line")
        .expect("claude should call build_requester_line");
    let system_prompt_fn = src
        .find("fn build_system_prompt")
        .expect("build_system_prompt should still exist");

    assert!(
        builder_call > system_prompt_fn,
        "build_requester_line looks like it moved into build_system_prompt — \
         the marker must live in the turn input, not the system prompt"
    );
    assert!(
        src[turn_input..].contains("write_all(turn_input"),
        "the composed turn_input must be what is piped to claude's stdin"
    );
}
