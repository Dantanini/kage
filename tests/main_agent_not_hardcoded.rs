//! Guard: the main agent's name comes from config, never from a literal in
//! production code. Walks every `*.rs` under `src/`, ignores everything from
//! the first `#[cfg(test)]` onward and comment lines, and fails on any
//! occurrence of the retired default name.

use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read src dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Production lines of `source` containing `needle`, as `(line_no, text)`.
fn offending_lines(source: &str, needle: &str) -> Vec<(usize, String)> {
    let production = match source.find("#[cfg(test)]") {
        Some(at) => &source[..at],
        None => source,
    };
    production
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim_start().starts_with("//"))
        .filter(|(_, l)| l.contains(needle))
        .map(|(i, l)| (i + 1, l.trim().to_string()))
        .collect()
}

#[test]
fn no_production_line_hardcodes_the_main_agent_name() {
    // Two pieces, so this file does not contain the needle itself.
    let needle = format!("{}{}", "\u{7e3d}", "\u{7ba1}");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    assert!(files.len() > 20, "the walk must actually find the sources");
    let mut hits = Vec::new();
    for f in &files {
        let text = std::fs::read_to_string(f).expect("read source");
        for (n, line) in offending_lines(&text, &needle) {
            hits.push(format!("{}:{n}: {line}", f.strip_prefix(&root).unwrap().display()));
        }
    }
    assert!(
        hits.is_empty(),
        "the main agent's name must come from RoutingConfig::main_agent(), not a literal:\n{}",
        hits.join("\n")
    );
}

#[test]
fn the_scan_skips_comments_and_test_modules_but_catches_code() {
    let needle = "Hub";
    let src = "// Hub in a comment\nlet a = \"Hub\";\n#[cfg(test)]\nlet b = \"Hub\";\n";
    assert_eq!(offending_lines(src, needle), vec![(2, "let a = \"Hub\";".to_string())]);
}

fn production(path: &str) -> String {
    let full = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    let text = std::fs::read_to_string(full).expect("read source");
    match text.find("#[cfg(test)]") {
        Some(at) => text[..at].to_string(),
        None => text,
    }
}

#[test]
fn startup_wires_the_configured_main_agent_into_every_consumer() {
    let main = production("src/main.rs");
    assert!(main.contains("let main_agent_name = cfg.routing.main_agent().to_string();"));
    // mail digest, startup notification, scheduler defaults, rules sync.
    assert!(main.contains("let agent = main_agent_name.clone();"));
    assert!(main.contains("main_agent_thread(&services.agents, &main_agent_name)"));
    assert!(main.contains(".with_main_agent(main_agent_name.clone())"));
    assert!(main.contains("rules_sync::init(&data_dir, cfg.routing.main_agent())"));
    // Both claude constructions and both codex app-server constructions.
    assert_eq!(main.matches(".with_main_agent(main_agent)").count(), 4);
}

#[test]
fn the_scheduler_hands_its_main_agent_to_the_nightly_maintenance() {
    let sched = production("src/cron/scheduler.rs");
    assert!(sched.contains("self.main_agent.as_deref(),"));
}
