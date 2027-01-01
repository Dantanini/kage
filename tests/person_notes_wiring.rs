
use std::collections::HashMap;

use kage::bot::person_notes::{self, PersonNoteRequest};
use kage::bot::startup_context::{build_requester_line, REQUESTER_MARKER};
use kage::config::RoleSpec;

fn roles() -> HashMap<String, RoleSpec> {
    let mut m = HashMap::new();
    m.insert(
        "owner".to_string(),
        RoleSpec { full_access: true, ..Default::default() },
    );
    m.insert(
        "red".to_string(),
        RoleSpec { display_name: Some("小青".to_string()), ..Default::default() },
    );
    m
}

#[test]
fn a_persons_note_reaches_their_turn_input_and_feedback_lands_in_their_file() {
    let roles = roles();
    let note = [PersonNoteRequest { role: None, note: "講短一點".to_string() }];

    // 還沒設定：不注入，也不假裝記下了。
    assert!(person_notes::people_dir().is_none());
    assert_eq!(build_requester_line(&roles, "red").lines().count(), 1);
    let rejects = person_notes::record_today(&roles, "red", &note);
    assert_eq!(rejects.len(), 1, "{rejects:?}");

    // 開機時做的那一步。
    let data = tempfile::tempdir().unwrap();
    let people = person_notes::install(data.path());
    assert_eq!(people, data.path().join("people"));
    assert_eq!(person_notes::people_dir(), Some(people.as_path()));
    assert!(!people.exists(), "no folder until someone has a note");

    // 沒有檔案的人照舊只有一行。
    let line = build_requester_line(&roles, "red");
    assert!(line.starts_with(REQUESTER_MARKER) && line.lines().count() == 1, "{line}");

    // 回饋 → 記進這一輪提問者那一份，帶今天（台北）的日期。
    let rejects = person_notes::record_today(&roles, "red", &note);
    assert!(rejects.is_empty(), "{rejects:?}");
    let today = chrono::Utc::now()
        .with_timezone(&kage::cron::taipei_offset())
        .format("%Y-%m-%d")
        .to_string();
    assert_eq!(
        std::fs::read_to_string(people.join("red.md")).unwrap(),
        format!("- [{today}] 講短一點\n")
    );

    let line = build_requester_line(&roles, "red");
    assert!(line.starts_with(REQUESTER_MARKER), "{line}");
    assert!(line.contains("小青（red）"), "{line}");
    assert!(
        line.ends_with(&format!(
            "\n{}\n- [{today}] 講短一點\n{}",
            person_notes::INJECT_HEADER,
            person_notes::INJECT_FOOTER
        )),
        "{line}"
    );
    assert_eq!(build_requester_line(&roles, "owner").lines().count(), 1);
}
