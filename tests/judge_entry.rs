//! Tool-free calls have one entry: `judge::ask`. A caller that matched on the
//! vendor answer itself, or started the call itself, would have to be found
//! and changed again for every new vendor.

use std::path::{Path, PathBuf};

fn production(source: &str) -> String {
    // The test module starts at the first of these; both spellings are in use.
    let cut = [["#[cfg", "(test)]\nmod "].concat(), ["#[cfg", "(all(test, unix))]\nmod "].concat()]
        .iter()
        .filter_map(|mark| source.find(mark.as_str()))
        .min()
        .unwrap_or(source.len());
    source[..cut]
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Files under `src/` whose production code contains `needle`.
fn users_of(needle: &str) -> Vec<String> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    let mut users: Vec<String> = files
        .iter()
        .filter(|path| production(&std::fs::read_to_string(path).unwrap()).contains(needle))
        .map(|path| path.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/"))
        .collect();
    users.sort();
    users
}

#[test]
fn only_the_judge_entry_asks_the_vendor_and_starts_the_call() {
    // The vendor answer is read where it is defined and in the entry.
    assert_eq!(users_of(&["Vendor::", "toolless_turn("].concat()), ["judge/mod.rs"]);
    // The call is started by the entry; the other file defines it and holds
    // the routing classifier, which is the Claude backend itself.
    assert_eq!(
        users_of(&["run_", "toolless"].concat()),
        ["judge/mod.rs", "router/claude_classifier.rs"]
    );
}

/// Each older caller still asks for what it asked before: the same model
/// choice, deadline and usage note, now as fields of one call.
#[test]
fn the_three_older_callers_go_through_the_entry() {
    let cases: [(&str, String, &[&[&str]]); 3] = [
        (
            "mail/pick.rs",
            ["crate::judge::", "ask(kind, ask)"].concat(),
            &[&["note: ", "None,"], &["claude: ClaudeModel { model, ", "effort: Some(effort) },"], &["deadline: ", "PICK_TIMEOUT,"]],
        ),
        (
            "cron/reply_language.rs",
            ["crate::judge::", "ask(REWRITE_DISPATCHER, ask)"].concat(),
            &[&["note: ", "Some(\"reply_language\"),"], &["claude: crate::judge::", "ClaudeModel::CAREFUL,"], &["        deadline", ",\n    };"]],
        ),
        (
            "cron/scheduler.rs",
            ["crate::judge::", "ask(kind, ask)"].concat(),
            &[
                &["note: ", "Some(\"proactive_followup\"),"],
                &["claude: crate::judge::", "ClaudeModel::CAREFUL,"],
                &["deadline: ", "Duration::from_secs(60),"],
                &["prompt: ", "&crate::proactive::judgment_prompt(&candidates),"],
            ],
        ),
    ];
    for (file, call, fields) in cases {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(file);
        let source = production(&std::fs::read_to_string(path).unwrap());
        assert!(source.contains(&call), "{file} asks through the shared entry");
        for field in fields {
            assert!(source.contains(&field.concat()), "{file}: {}", field.concat());
        }
    }
}
