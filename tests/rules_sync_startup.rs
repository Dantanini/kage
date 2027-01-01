//! Startup wiring of the per-turn rules: once `rules_sync::init` has been
//! given a data dir and the configured main agent, every turn's rules name that
//! main agent, the delivered-rules record lives under that data dir, and the
//! card-only path builds the same must-know card. Lives in its own integration
//! test file because `init` stores process-wide state.

use std::sync::OnceLock;

use kage::bot::rules_sync;
use kage::bot::startup_context::{must_know_card, shared_rules_text};

static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();

/// Initialise the rules store exactly once for this process.
fn setup() -> &'static std::path::Path {
    DIR.get_or_init(|| {
        let dir = tempfile::tempdir().expect("temp dir");
        rules_sync::init(dir.path(), "Hub");
        dir
    })
    .path()
}

#[test]
fn the_configured_main_agent_reaches_the_per_turn_rules() {
    setup();
    let p = rules_sync::turn_preamble("writer");
    assert!(p.delivers.is_some(), "first turn must deliver the full rules");
    assert!(p.text.starts_with(rules_sync::UPDATE_HEAD));
    assert!(p.text.contains(&shared_rules_text("writer", "Hub")));
    assert!(p.text.contains("agent=Hub"), "rules must name the configured main agent");
}

#[test]
fn init_records_delivered_rules_under_the_data_dir() {
    let dir = setup();
    let p = rules_sync::turn_preamble("planner");
    assert!(p.delivers.is_some());
    rules_sync::mark_delivered("planner", &p);
    assert!(dir.join(rules_sync::STATE_FILE).exists(), "state file under the data dir");
    let again = rules_sync::turn_preamble("planner");
    assert_eq!(again.delivers, None);
    assert_eq!(again.text, must_know_card("planner", "Hub"));
}

#[test]
fn card_only_is_the_must_know_card() {
    setup();
    let card = rules_sync::card_only("archivist");
    assert_eq!(card, must_know_card("archivist", "Hub"));
    assert!(!card.is_empty());
    assert!(card.lines().any(|l| l.starts_with("- ")), "card carries at least one rule line");
}
