//! What the nightly run counts after an agent's tidy turn.
//!
//! The tidy prompt asks for three things that are easy to ask for and easy to
//! skip: merge into an existing file instead of writing a second copy, keep
//! every file reachable from an index, and actually shed lines. Each gets a
//! number in the nightly report, counted by the program after the turn — the
//! agent's own account of its tidy is not the measurement.
//!
//! Definitions, kept simple on purpose so one night's scan stays linear in the
//! size of the repository (no pairwise comparison of files or paragraphs):
//!
//! - **Live Markdown**: `.md` files under version control, as they stand in
//!   the work tree after the turn, outside any folder
//!   named `archive` and any folder whose name starts with a dot. Untracked
//!   and ignored files are not memory; archived material has been parked on
//!   purpose; dot folders hold tool settings.
//! - **Duplicate paragraphs**: split every live file into paragraphs (blank
//!   line, heading, or the start of a list item ends one), drop the list
//!   marker, collapse whitespace. A paragraph of at least
//!   [`MIN_PARAGRAPH_BYTES`] whose text is *exactly* equal to one seen earlier
//!   in the scan counts once. Three identical copies count as two. Reworded
//!   copies are not found.
//! - **Files no index mentions**: an index is any `INDEX.md`, or one of the
//!   four layer files at the root. A live file that is not itself an index
//!   counts when its file name appears in no index. Matching is by file name
//!   only, so two files with the same name in different folders are both
//!   covered by one mention. Emphasis marks, backticks, brackets and link
//!   syntax around a name do not hide it.
//! - **Net deleted lines**: over live Markdown, lines removed minus lines
//!   added between the commit before the tidy turn and the files as they
//!   stand after it (edits the turn left uncommitted included).
//!   A move between live folders nets to zero; a move into an archive folder
//!   counts as removed. Negative means the memory grew.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::path::Path;

use super::maintenance::{run_git, secret_content, truncate};
use crate::memsearch::split::paragraphs;

/// The tidy turn starts a line with this to say what it moved or merged.
pub(super) const STRUCTURE_LABEL: &str = "結構調整";

/// Folder the tidy turn is told to park removed content in: the one the log
/// rotation already archives into, so there is a single archive per
/// repository. Any folder named `archive` is left out of the counts, this one
/// included.
pub(super) fn archive_dir() -> &'static str {
    let rel = crate::kokoro::repo_files::LOG_ARCHIVE.rel;
    rel.rsplit_once('/').map_or(rel, |(dir, _)| dir)
}

/// Longest structure note quoted in the report, in characters.
const STRUCTURE_NOTE_MAX_CHARS: usize = 200;

/// Pathspec for live Markdown (see the module notes).
const LIVE_MARKDOWN: [&str; 3] =
    [":(glob)**/*.md", ":(exclude,glob)**/archive/**", ":(exclude,glob)**/.*/**"];

/// Layer files at the root that count as indexes.
const LAYER_FILES: [&str; 4] = ["TLDR.md", "SUMMARY.md", "CONTEXT.md", "FULL.md"];

// Shorter paragraphs are not compared. Chosen: 60 bytes, about 20 CJK
// characters or one line of Latin text. Not chosen: comparing everything —
// headings, separators and one-word list items repeat across files by design
// and would drown the number.
const MIN_PARAGRAPH_BYTES: usize = 60;

// Largest file read, and the most bytes read in one scan. Past either limit
// the rest is left out and the report says the count is partial. Not chosen:
// reading everything — one oversized repository would stall the nightly run,
// which holds every lane while it works.
const SCAN_MAX_FILE_BYTES: u64 = 1024 * 1024;
const SCAN_MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

/// The three counts for one repository after its tidy turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct TidyMetrics {
    /// Paragraphs that repeat an earlier one word for word.
    pub duplicate_paragraphs: usize,
    /// Live files whose name appears in no index.
    pub unindexed_files: usize,
    /// Lines removed minus lines added since the tidy turn started; `None`
    /// when git could not say (no commit to compare against).
    pub net_deleted_lines: Option<i64>,
    /// Some files were too large, or the scan hit its byte limit.
    pub partial: bool,
}

impl TidyMetrics {
    /// The line for the nightly report.
    pub(super) fn report_line(&self) -> String {
        let net = match self.net_deleted_lines {
            Some(n) if n >= 0 => format!("淨刪 {n} 行"),
            Some(n) => format!("淨增 {} 行", n.unsigned_abs()),
            None => "淨刪行數讀不到".to_string(),
        };
        let mut line = format!(
            "重複段落 {}、沒被索引提到 {} 檔、{net}",
            self.duplicate_paragraphs, self.unindexed_files
        );
        if self.partial {
            line.push_str("（檔案太大或太多，只量了一部分）");
        }
        line
    }
}

/// The current commit, or `None` when the repository has none yet.
pub(super) async fn head(repo: &Path) -> Option<String> {
    let out = run_git(repo, &["rev-parse", "--verify", "--quiet", "HEAD"]).await.ok()?;
    Some(out.trim().to_string()).filter(|sha| !sha.is_empty())
}

/// Count the three numbers for `repo`. `before` is the commit the tidy turn
/// started from. `Err` when the tracked files cannot be listed.
pub(super) async fn measure(repo: &Path, before: Option<&str>) -> Result<TidyMetrics, String> {
    let mut args = vec!["ls-files", "-z", "--"];
    args.extend(LIVE_MARKDOWN);
    let listed = run_git(repo, &args).await?;
    let files: Vec<&str> = listed.split('\0').filter(|p| !p.is_empty()).collect();
    let mut metrics = scan(repo, &files);
    metrics.net_deleted_lines = match before {
        Some(before) => net_deleted_lines(repo, before).await,
        None => None,
    };
    Ok(metrics)
}

/// Lines removed minus lines added in live Markdown since `before`.
async fn net_deleted_lines(repo: &Path, before: &str) -> Option<i64> {
    // Compared with the files as they stand, not with the newest commit: the
    // scan reads the same files, so an edit the turn failed to commit moves
    // all three numbers together instead of only two of them.
    //
    // Renames are not paired up: a moved file is its lines removed in one
    // place and added in another, which already nets to zero.
    let mut args = vec!["diff", "--numstat", "--no-renames", before, "--"];
    args.extend(LIVE_MARKDOWN);
    let out = run_git(repo, &args).await.ok()?;
    Some(net_from_numstat(&out))
}

/// Sum of `deleted - added` over `git diff --numstat` rows. Binary rows
/// (`-\t-\t…`) carry no line counts and are skipped.
fn net_from_numstat(out: &str) -> i64 {
    out.lines()
        .filter_map(|row| {
            let mut fields = row.split('\t');
            let added: i64 = fields.next()?.parse().ok()?;
            let deleted: i64 = fields.next()?.parse().ok()?;
            Some(deleted - added)
        })
        .sum()
}

/// Read the listed files once and count duplicates and unindexed files.
fn scan(repo: &Path, files: &[&str]) -> TidyMetrics {
    let mut metrics = TidyMetrics::default();
    // 64-bit digests, not the text: memory stays flat however large the
    // repository is. A collision would overcount by one.
    let mut seen: HashSet<u64> = HashSet::new();
    let mut mentioned: HashSet<String> = HashSet::new();
    let mut candidates: Vec<&str> = Vec::new();
    let mut read_bytes: u64 = 0;

    for &rel in files {
        let path = repo.join(rel);
        // Symlinks and anything that is not a regular file are not read.
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if !meta.is_file() {
            continue;
        }
        let index = is_index(rel);
        if !index {
            candidates.push(rel);
        }
        if meta.len() > SCAN_MAX_FILE_BYTES || read_bytes + meta.len() > SCAN_MAX_TOTAL_BYTES {
            metrics.partial = true;
            continue;
        }
        let Ok(raw) = std::fs::read(&path) else { continue };
        read_bytes += raw.len() as u64;
        let text = String::from_utf8_lossy(&raw);
        if index {
            collect_mentions(&text, &mut mentioned);
        }
        for paragraph in paragraphs(&text) {
            if paragraph.len() >= MIN_PARAGRAPH_BYTES && !seen.insert(digest(&paragraph)) {
                metrics.duplicate_paragraphs += 1;
            }
        }
    }

    metrics.unindexed_files = candidates
        .iter()
        .filter(|rel| !mentioned.contains(file_name(rel)))
        .count();
    metrics
}

fn digest(text: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

fn file_name(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

/// `INDEX.md` in any folder, or a layer file at the root.
fn is_index(rel: &str) -> bool {
    file_name(rel) == "INDEX.md" || LAYER_FILES.contains(&rel)
}

/// Add every Markdown file name written in `text` to `names`.
fn collect_mentions(text: &str, names: &mut HashSet<String>) {
    let boundary =
        |c: char| c.is_whitespace() || "`*~()[]<>\"'|,;:!?（）「」『』【】《》“”‘’，、；：。！？".contains(c);
    for token in text.split(boundary) {
        let name = file_name(token);
        // Cut after the extension so an anchor or a trailing full stop does
        // not hide the mention.
        if let Some(at) = name.rfind(".md") {
            let name = &name[..at + 3];
            names.insert(name.to_string());
            // `_name.md_` is emphasis around `name.md`, and `_name.md` can
            // also be a real file: both readings count as mentioned.
            let bare = name.trim_start_matches('_');
            if bare.len() != name.len() {
                names.insert(bare.to_string());
            }
        }
    }
}

/// What the tidy turn said it moved or merged: every line of its reply that
/// starts with [`STRUCTURE_LABEL`], list and bold marks aside, joined.
pub(super) fn structure_note_from_reply(reply: &str) -> Option<String> {
    let marks = |c: char| c.is_whitespace() || "*_`-・•>#".contains(c);
    let notes: Vec<&str> = reply
        .lines()
        .filter_map(|line| {
            let rest = line.trim_start_matches(marks).strip_prefix(STRUCTURE_LABEL)?;
            let rest = rest.trim_start_matches(marks).strip_prefix(['：', ':'])?;
            Some(rest.trim().trim_end_matches(['*', '_']).trim()).filter(|r| !r.is_empty())
        })
        .collect();
    if notes.is_empty() {
        return None;
    }
    let joined = notes.join("；");
    if secret_content(joined.as_bytes()) {
        return Some("說明裡有像金鑰的內容，沒有轉貼".to_string());
    }
    Some(truncate(&joined, STRUCTURE_NOTE_MAX_CHARS))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn write(dir: &Path, rel: &str, text: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn commit_all(dir: &Path, message: &str) -> String {
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "--quiet", "-m", message]);
        git(dir, &["rev-parse", "HEAD"])
    }

    fn new_repo(dir: &Path) {
        git(dir, &["init", "--quiet"]);
        git(dir, &["config", "--local", "user.name", "Test Runner"]);
        git(dir, &["config", "--local", "user.email", "runner@example.invalid"]);
        git(dir, &["config", "--local", "commit.gpgsign", "false"]);
        let hooks = dir.join(".git/hooks");
        git(dir, &["config", "--local", "core.hooksPath", hooks.to_str().unwrap()]);
    }

    /// Long enough to be compared (well over the minimum).
    const FACT: &str = "The spare key for the storage room hangs behind the second shelf on the left.";

    #[test]
    fn paragraphs_end_at_blank_lines_headings_and_list_items() {
        let got = paragraphs("# Title\nfirst line\n  wraps   here\n\n- item one\n  continues\n* item two\n3. item three\n4) item four\n");
        assert_eq!(
            got,
            vec!["# Title", "first line wraps here", "item one continues", "item two", "item three", "item four"]
        );
        // Not list markers: a rule, bold text, a number without a full stop.
        assert_eq!(paragraphs("---\n**bold** text\n2030 plans"), vec!["--- **bold** text 2030 plans"]);
    }

    #[test]
    fn a_paragraph_repeated_word_for_word_counts_once_per_extra_copy() {
        let dir = tempdir().unwrap();
        write(dir.path(), "memory/a.md", &format!("# A\n\n{FACT}\n"));
        // Same text as a list item with different spacing, twice more.
        write(dir.path(), "memory/b.md", &format!("- {}\n- other\n", FACT.replace(' ', "  ")));
        write(dir.path(), "notes/c.md", &format!("1. {FACT}\n"));
        // A reworded copy is not found; a short repeated line is not compared.
        write(dir.path(), "notes/d.md", &format!("{FACT} Really.\n\n- other\n"));
        let m = scan(dir.path(), &["memory/a.md", "memory/b.md", "notes/c.md", "notes/d.md"]);
        assert_eq!(m.duplicate_paragraphs, 2, "{m:?}");
        assert!(!m.partial);
    }

    #[test]
    fn a_file_counts_as_unindexed_until_an_index_names_it() {
        let dir = tempdir().unwrap();
        write(dir.path(), "INDEX.md", "- [topics](memory/topic.md#top) — notes.\n- see `memory/deep/listed.md`.\n");
        write(dir.path(), "TLDR.md", "Details in memory/from-layer.md。\n");
        // Bare names written with emphasis marks are still mentions.
        write(dir.path(), "memory/INDEX.md", "nested index, mentions nested.md\n- **bold.md**：說明\n- _italic.md_ and ~~struck.md~~\n");
        for rel in [
            "memory/topic.md", "memory/deep/listed.md", "memory/from-layer.md", "memory/nested.md",
            "memory/bold.md", "memory/italic.md", "memory/struck.md",
        ] {
            write(dir.path(), rel, "x\n");
        }
        write(dir.path(), "memory/orphan.md", "x\n");
        write(dir.path(), "memory/TLDR.md", "a layer name below the root is an ordinary file\n");
        let files = [
            "INDEX.md", "TLDR.md", "memory/INDEX.md", "memory/topic.md", "memory/deep/listed.md",
            "memory/from-layer.md", "memory/nested.md", "memory/orphan.md", "memory/TLDR.md",
            "memory/bold.md", "memory/italic.md", "memory/struck.md",
        ];
        let m = scan(dir.path(), &files);
        // orphan.md and memory/TLDR.md: no index names either. The indexes
        // themselves are never counted.
        assert_eq!(m.unindexed_files, 2, "{m:?}");
    }

    #[test]
    fn a_file_too_large_to_read_marks_the_count_partial_but_can_still_be_indexed() {
        let dir = tempdir().unwrap();
        write(dir.path(), "INDEX.md", "big.md\n");
        write(dir.path(), "big.md", &"x".repeat(SCAN_MAX_FILE_BYTES as usize + 1));
        let m = scan(dir.path(), &["INDEX.md", "big.md"]);
        assert!(m.partial);
        assert_eq!(m.unindexed_files, 0);
        assert!(m.report_line().contains("只量了一部分"), "{}", m.report_line());
    }

    #[test]
    fn numstat_rows_sum_to_deleted_minus_added() {
        assert_eq!(net_from_numstat("1\t5\ta.md\n0\t2\tb.md\n-\t-\timage.md\n"), 6);
        assert_eq!(net_from_numstat("7\t0\ta.md\n"), -7);
        assert_eq!(net_from_numstat(""), 0);
    }

    #[test]
    fn the_report_line_says_grew_or_unknown_in_words() {
        let mut m = TidyMetrics { duplicate_paragraphs: 3, unindexed_files: 12, net_deleted_lines: Some(40), partial: false };
        assert_eq!(m.report_line(), "重複段落 3、沒被索引提到 12 檔、淨刪 40 行");
        m.net_deleted_lines = Some(-5);
        assert!(m.report_line().ends_with("淨增 5 行"), "{}", m.report_line());
        m.net_deleted_lines = None;
        assert!(m.report_line().ends_with("淨刪行數讀不到"), "{}", m.report_line());
    }

    #[tokio::test]
    async fn measure_counts_tracked_live_markdown_and_nets_the_lines() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        new_repo(repo);
        write(repo, "INDEX.md", "- memory/kept.md\n");
        write(repo, "memory/kept.md", &format!("{FACT}\n\nline two\n\nline three\n"));
        write(repo, "memory/copy.md", &format!("{FACT}\n"));
        write(repo, "memory/old.md", "one\ntwo\nthree\nfour\n");
        write(repo, "memory/moved.md", "stays the same\n");
        write(repo, "memory/data.txt", "a\nb\nc\n");
        // Tool settings in a dot folder are not memory.
        write(repo, ".tools/notes.md", &format!("{FACT}\n"));
        let before = commit_all(repo, "before");

        // Before any tidy: one duplicate, three files no index names.
        let m = measure(repo, Some(&before)).await.unwrap();
        assert_eq!((m.duplicate_paragraphs, m.unindexed_files, m.net_deleted_lines), (1, 3, Some(0)), "{m:?}");

        // The tidy: drop the copy (1 line), park old.md in the archive
        // (4 lines leave live memory), move a file between live folders
        // (nets to zero), trim two lines, list the moved file, and leave an
        // untracked scratch file plus a non-Markdown edit that do not count.
        std::fs::remove_file(repo.join("memory/copy.md")).unwrap();
        assert_eq!(archive_dir(), "memory/archive");
        std::fs::create_dir_all(repo.join(archive_dir())).unwrap();
        git(repo, &["mv", "memory/old.md", "memory/archive/old.md"]);
        std::fs::create_dir_all(repo.join("topics")).unwrap();
        git(repo, &["mv", "memory/moved.md", "topics/moved.md"]);
        write(repo, "memory/kept.md", &format!("{FACT}\n"));
        write(repo, "INDEX.md", "- memory/kept.md\n- topics/moved.md\n");
        write(repo, "memory/data.txt", "a\n");
        write(repo, ".tools/notes.md", "");
        commit_all(repo, "tidy");
        write(repo, "scratch.md", &format!("{FACT}\n"));

        let m = measure(repo, Some(&before)).await.unwrap();
        assert_eq!(m.duplicate_paragraphs, 0, "the untracked copy is not memory: {m:?}");
        assert_eq!(m.unindexed_files, 0, "archived and untracked files are not counted: {m:?}");
        // -1 (copy) -4 (archived) -4 (kept.md: two lines and two blanks) +1 (index line)
        assert_eq!(m.net_deleted_lines, Some(8), "{m:?}");

        // An edit the turn left uncommitted is counted by all three numbers
        // alike: they describe the tracked files as they stand, so a failed
        // commit cannot make one number disagree with the others.
        write(repo, "INDEX.md", "- memory/kept.md\n");
        write(repo, "memory/kept.md", &format!("{FACT}\n\n- {FACT}\n"));
        let m = measure(repo, Some(&before)).await.unwrap();
        // One index line fewer than committed (9), two lines more in kept.md (7).
        assert_eq!((m.duplicate_paragraphs, m.unindexed_files, m.net_deleted_lines), (1, 1, Some(7)), "{m:?}");

        assert_eq!(measure(repo, None).await.unwrap().net_deleted_lines, None);
        assert_eq!(head(repo).await.as_deref(), Some(git(repo, &["rev-parse", "HEAD"]).as_str()));
    }

    #[tokio::test]
    async fn a_folder_without_a_repository_is_an_error_not_three_zeros() {
        let dir = tempdir().unwrap();
        assert!(measure(dir.path(), None).await.is_err());
        assert_eq!(head(dir.path()).await, None);
    }

    #[test]
    fn the_structure_note_is_every_labelled_line_of_the_reply() {
        assert_eq!(structure_note_from_reply("整理完成。\n今晚沒有調整結構。"), None);
        assert_eq!(structure_note_from_reply("結構調整：\n"), None, "a label with nothing after it says nothing");
        assert_eq!(
            structure_note_from_reply("done\n- **結構調整**：把 `memory/a.md` 併進 `memory/b.md`\n其他"),
            Some("把 `memory/a.md` 併進 `memory/b.md`".to_string())
        );
        assert_eq!(
            structure_note_from_reply("結構調整: moved x\n結構調整：merged y"),
            Some("moved x；merged y".to_string())
        );
        let long = format!("結構調整：{}", "搬".repeat(500));
        assert!(structure_note_from_reply(&long).unwrap().chars().count() <= STRUCTURE_NOTE_MAX_CHARS + 1);
        // A token shape, assembled here so the source holds no such string.
        let token = format!("{}{}", ["gh", "p_"].concat(), "a1".repeat(20));
        let quoted = structure_note_from_reply(&format!("結構調整：moved {token} to notes")).unwrap();
        assert!(!quoted.contains(&token) && quoted.contains("沒有轉貼"), "{quoted}");
    }
}
