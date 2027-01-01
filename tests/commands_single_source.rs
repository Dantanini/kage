//! Guard: every slash command keyword is written in exactly one place,
//! `src/bot/commands.rs`. Matching code and the Telegram menus read the
//! table; a raw `"/word"` literal anywhere else under `src/` fails here.

use std::path::{Path, PathBuf};

use kage::bot::commands::CommandId;

/// Literals that look like a command but are not one. Each needs a reason.
const ALLOWLIST: &[(&str, &str)] = &[
    ("/admin", "default value of the owner command prefix setting, not a bot command"),
    ("/proc", "filesystem path read when walking the process tree"),
    ("/bot", "URL path segment that log redaction masks"),
    ("/login", "text searched for to detect a CLI authentication failure"),
    ("/cancel", "reply word inside the scaffolder state machine, not a bot command"),
];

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

/// `(line_number, literal)` for every `"/<2..=20 lowercase or _>"` literal in
/// production code (everything before the first test marker, minus comments).
fn command_like_literals(source: &str) -> Vec<(usize, String)> {
    let marker = ["#[cfg(", "test)]"].concat();
    let end = source.find(&marker).unwrap_or(source.len());
    let mut found = Vec::new();
    for (idx, line) in source[..end].lines().enumerate() {
        if line.trim_start().starts_with("//") {
            continue;
        }
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'"' && bytes.get(i + 1) == Some(&b'/') {
                let body: Vec<u8> = bytes[i + 2..]
                    .iter()
                    .copied()
                    .take_while(|b| b.is_ascii_lowercase() || *b == b'_')
                    .collect();
                if (2..=20).contains(&body.len()) && bytes.get(i + 2 + body.len()) == Some(&b'"') {
                    let word = String::from_utf8(body).expect("ascii");
                    found.push((idx + 1, format!("/{word}")));
                }
            }
            i += 1;
        }
    }
    found
}

fn src_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

#[test]
fn no_command_keyword_literal_outside_the_registry() {
    let mut files = Vec::new();
    rust_files(&src_dir(), &mut files);
    assert!(files.len() > 50, "walked too few files: {}", files.len());
    let mut offenders = Vec::new();
    for file in files {
        let rel = file.strip_prefix(src_dir()).unwrap().to_string_lossy().replace('\\', "/");
        if rel == "bot/commands.rs" {
            continue;
        }
        let source = std::fs::read_to_string(&file).expect("read source");
        for (line, literal) in command_like_literals(&source) {
            if !ALLOWLIST.iter().any(|(allowed, _)| *allowed == literal) {
                offenders.push(format!("src/{rel}:{line}: \"{literal}\""));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "slash-command literals found outside the registry. Register the command in \
         src/bot/commands.rs and take its keyword from CommandId instead:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn allowlist_entries_have_reasons_and_are_not_registry_keywords() {
    for (literal, reason) in ALLOWLIST {
        assert!(!reason.trim().is_empty(), "{literal} needs a reason");
        assert!(
            CommandId::ALL.iter().all(|c| c.keyword() != *literal),
            "{literal} is a registered command; it must not be allowlisted"
        );
    }
}

#[test]
fn every_keyword_is_a_literal_in_the_registry_only() {
    let registry = std::fs::read_to_string(src_dir().join("bot/commands.rs")).expect("read registry");
    let in_registry: Vec<String> =
        command_like_literals(&registry).into_iter().map(|(_, l)| l).collect();
    for id in CommandId::ALL {
        assert!(
            in_registry.iter().any(|l| l == id.keyword()),
            "{} is not written in src/bot/commands.rs",
            id.keyword()
        );
    }
    let mut files = Vec::new();
    rust_files(&src_dir(), &mut files);
    for file in files {
        if file.ends_with("bot/commands.rs") {
            continue;
        }
        let source = std::fs::read_to_string(&file).expect("read source");
        for (line, literal) in command_like_literals(&source) {
            assert!(
                CommandId::ALL.iter().all(|c| c.keyword() != literal),
                "{}:{line}: keyword {literal} written outside the registry",
                file.display()
            );
        }
    }
}
