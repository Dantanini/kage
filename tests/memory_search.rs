//! The `kage-search` command as a process: what it prints, how it exits, and
//! that it only ever reads the index built from the repository it is run in.
use std::path::Path;
use std::process::{Command, Output};

const TIDE: &str = "潮汐表掛在港務辦公室門口，全年都看得到，每個月初會換上新的一張。";
const LEDGER: &str = "The pay ledger for the harbour crew is kept in the locked drawer of the office.";

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn repo_with(rel: &str, text: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q"]);
    let path = dir.path().join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "-q", "-m", "init"]);
    dir
}

fn search(cwd: &Path, data: Option<&Path>, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kage-search"));
    // A temporary directory of its own each time: nothing is carried from one
    // run to the next outside the data directory, and the machine's is left alone.
    let temp = tempfile::tempdir().unwrap();
    command.current_dir(cwd).args(args).env_remove("KAGE_V3_DATA_DIR").env("TMPDIR", temp.path());
    if let Some(data) = data {
        command.env("KAGE_V3_DATA_DIR", data);
    }
    command.output().unwrap()
}

fn text(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn it_prints_where_the_passage_is_and_exits_by_whether_it_found_any() {
    let repo = repo_with("notes/harbour.md", &format!("# Harbour\n\n## Tides\n\n{TIDE}\n"));
    let found = search(&repo.path().join("notes"), None, &["潮汐表在哪"]);
    assert_eq!(found.status.code(), Some(0), "{}", String::from_utf8_lossy(&found.stderr));
    let shown = text(&found);
    assert!(shown.starts_with("找到 1 段"), "{shown}");
    assert!(shown.contains("1. notes/harbour.md:5｜Tides\n   潮汐表掛在港務辦公室門口"), "{shown}");

    assert_eq!(search(repo.path(), None, &["zzzz"]).status.code(), Some(1));
    assert_eq!(search(repo.path(), None, &[]).status.code(), Some(2));
    assert_eq!(search(repo.path(), None, &["--agent", "other", "潮汐"]).status.code(), Some(2));
    let outside = tempfile::tempdir().unwrap();
    assert_eq!(search(outside.path(), None, &["潮汐"]).status.code(), Some(2));
    let help = search(repo.path(), None, &["--help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(text(&help).starts_with("usage: kage-search"));
}

#[test]
fn run_from_one_repository_it_never_shows_what_another_repository_indexed() {
    let mine = repo_with("notes/a.md", &format!("{TIDE}\n"));
    let other = repo_with("notes/b.md", &format!("{LEDGER}\n"));
    assert_eq!(search(mine.path(), None, &["潮汐表"]).status.code(), Some(0));
    let data = tempfile::tempdir().unwrap();
    // The other repository's index claims a file of the same name, size and
    // modification time as the one here, so only the check on which
    // repository an index was built from keeps its passages out.
    let meta = std::fs::metadata(mine.path().join("notes/a.md")).unwrap();
    let nanos = meta.modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64;
    let theirs = data.path().join("memsearch-index/other");
    std::fs::create_dir_all(&theirs).unwrap();
    let root = std::fs::canonicalize(other.path()).unwrap();
    std::fs::write(
        theirs.join("passages.jsonl"),
        format!(
            "{}\n{}\n{}\n{}\n{}\n",
            serde_json::json!({"v": 1, "repo": root, "built": "night"}),
            serde_json::json!({"f": "notes/a.md", "z": meta.len(), "m": nanos, "t": ""}),
            serde_json::json!({"l": 1, "s": "", "d": "", "h": "00", "x": LEDGER}),
            serde_json::json!({"f": "notes/b.md", "z": 0, "m": 0, "t": ""}),
            serde_json::json!({"l": 1, "s": "", "d": "", "h": "01", "x": LEDGER}),
        ),
    )
    .unwrap();
    let there = search(other.path(), Some(data.path()), &["pay", "ledger"]);
    assert!(text(&there).contains("pay ledger"), "the other repository finds its own: {}", text(&there));

    let here = search(mine.path(), Some(data.path()), &["--keep", "pay", "ledger", "office"]);
    let shown = text(&here);
    assert!(!shown.contains("pay ledger") && !shown.contains("notes/b.md"), "{shown}");
    assert!(shown.contains("沒有上一輪可保留"), "{shown}");
    assert!(shown.contains("還沒有索引"), "{shown}");
    // The second try keeps this repository's own previous round.
    assert_eq!(search(mine.path(), Some(data.path()), &["潮汐表"]).status.code(), Some(0));
    let again = text(&search(mine.path(), Some(data.path()), &["--keep", "pay", "ledger", "office"]));
    assert!(again.contains("1. notes/a.md:1｜上一輪") && !again.contains("pay ledger"), "{again}");
}

/// Run where the data directory cannot be written (a sandbox that allows the
/// working folder and temporary files only), the second try still gets the
/// first one's passages: they are kept under the temporary directory.
#[test]
fn keep_works_when_only_the_temporary_directory_can_be_written() {
    let repo = repo_with("notes/harbour.md", &format!("# Harbour\n\n## Tides\n\n{TIDE}\n\n## Pay\n\n{LEDGER}\n"));
    let data = tempfile::tempdir().unwrap();
    // Nothing can be created under a regular file.
    std::fs::write(data.path().join("memsearch-index"), "").unwrap();
    let temp = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kage-search"));
        command.current_dir(repo.path()).args(args).env("KAGE_V3_DATA_DIR", data.path()).env("TMPDIR", temp.path());
        text(&command.output().unwrap())
    };
    let first = run(&["潮汐表"]);
    assert!(first.contains("1. notes/harbour.md:5｜Tides") && !first.contains("存不下來"), "{first}");
    let second = run(&["--keep", "ledger"]);
    assert!(second.contains("1. notes/harbour.md:5｜Tides｜上一輪"), "{second}");
    assert!(second.contains("notes/harbour.md:9｜Pay"), "{second}");
}
