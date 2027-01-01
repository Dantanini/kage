
use std::collections::HashMap;

use kage::bot::startup_context::{
    bounded_response_rules, shared_forum_visibility_rules, BOUNDED_RESPONSE_MARKER,
    SHARED_FORUM_MARKER,
};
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
    m
}

/// The block itself must carry the marker the rest of this file keys on, and
/// must actually say the thing that changes behaviour: report the plan before
/// starting, rather than starting and reporting afterwards.
#[test]
fn the_rule_says_report_the_plan_before_starting() {
    let r = bounded_response_rules();
    assert!(r.contains(BOUNDED_RESPONSE_MARKER), "marker missing:\n{r}");
    let low = r.to_lowercase();
    assert!(
        low.contains("do not begin") && low.contains("wait for a go-ahead"),
        "the rule must stop execution and hand the decision back, not merely \
         advise brevity:\n{r}"
    );
    assert!(
        low.contains("leave out"),
        "stating what is EXCLUDED is what makes the plan cuttable:\n{r}"
    );
}

/// The two dispatchers that assemble their own prompt string. These are the
/// ones that historically drift, because adding a shared rule elsewhere does
/// not touch them.
#[test]
fn codex_cli_prompt_carries_the_scoping_rule() {
    let dir = tempfile::TempDir::new().unwrap();
    let prompt = kage::bot::codex_cli_dispatcher::CodexCliDispatcher::new()
        .with_roles(roles())
        .build_combined_prompt_for_test(dir.path(), "owner", "幫我全面檢查一下");

    assert!(
        prompt.contains(BOUNDED_RESPONSE_MARKER),
        "codex-cli prompt is missing the scoping rule:\n{prompt}"
    );
}

/// claude and codex-app-server both draw their grounding from the shared
/// builder, so asserting on the builder covers both — but only as long as they
/// keep calling it, which `dispatcher_requester_parity.rs` already guards.
#[test]
fn shared_grounding_carries_the_scoping_rule() {
    let dir = tempfile::TempDir::new().unwrap();
    let grounding = kage::bot::startup_context::build_memory_grounding(dir.path(), "總管", "Hub");

    assert!(
        grounding.contains(BOUNDED_RESPONSE_MARKER),
        "the shared grounding is missing the scoping rule, so both claude- and \
         codex-app-server-backed agents lose it:\n{grounding}"
    );
}

#[test]
fn the_reinject_payload_carries_the_scoping_rule() {
    let dir = tempfile::TempDir::new().unwrap();
    let reinject = kage::bot::startup_context::build_reinject(dir.path(), "總管", "Hub");

    assert!(
        reinject.contains(BOUNDED_RESPONSE_MARKER),
        "a rule absent from the reinject payload expires at the first \
         compaction and never returns — which is how 財務 spent five weeks \
         ignoring the HTML template:\n{reinject}"
    );
}

#[test]
fn the_rule_says_chat_visible_content_is_not_a_leak() {
    let r = shared_forum_visibility_rules();
    assert!(r.contains(SHARED_FORUM_MARKER), "marker missing:\n{r}");
    assert!(
        r.contains("不是洩密"),
        "the rule must say quoting chat-visible content is not a leak:\n{r}"
    );
    assert!(
        r.contains("仍照原規則"),
        "the rule must keep memory-layer fences intact:\n{r}"
    );
}

#[test]
fn codex_cli_prompt_carries_the_shared_forum_rule() {
    let dir = tempfile::TempDir::new().unwrap();
    let prompt = kage::bot::codex_cli_dispatcher::CodexCliDispatcher::new()
        .with_roles(roles())
        .build_combined_prompt_for_test(dir.path(), "owner", "小藍剛剛說了什麼？");

    assert!(
        prompt.contains(SHARED_FORUM_MARKER),
        "codex-cli prompt is missing the shared-forum visibility rule:\n{prompt}"
    );
}


/// claude and codex-app-server both draw from the shared builder — covered as
/// long as they keep calling it (`dispatcher_requester_parity.rs` guards that).
#[test]
fn shared_grounding_carries_the_shared_forum_rule() {
    let dir = tempfile::TempDir::new().unwrap();
    let grounding = kage::bot::startup_context::build_memory_grounding(dir.path(), "健康", "Hub");

    assert!(
        grounding.contains(SHARED_FORUM_MARKER),
        "the shared grounding is missing the shared-forum visibility rule:\n{grounding}"
    );
}

/// A rule absent from the reinject payload expires at the first compaction —
/// and boundary mistakes cluster in LONG conversations, which is exactly when
/// compaction fires. The compact form must survive there.
#[test]
fn the_reinject_payload_carries_the_shared_forum_rule() {
    let dir = tempfile::TempDir::new().unwrap();
    let reinject = kage::bot::startup_context::build_reinject(dir.path(), "健康", "Hub");

    assert!(
        reinject.contains(SHARED_FORUM_MARKER),
        "the reinject payload is missing the shared-forum visibility rule:\n{reinject}"
    );
}
