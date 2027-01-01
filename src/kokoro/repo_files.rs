//! Every file kage itself writes into an agent's memory repository, in one list.
//!
//! "kage itself" means the program, not the agent model working in the repo.
//! Each entry says what version control should do with the file:
//!
//! - [`Keep::Record`] — history worth keeping. The nightly maintenance commits
//!   it itself before asking whether the agent has new material, so kage's own
//!   writing never wakes the agent.
//! - [`Keep::Scratch`] — a queue, marker or temporary file that is read and
//!   deleted, or rewritten in place. It never belongs in version control: the
//!   nightly maintenance lists it in `.git/info/exclude` and untracks it if an
//!   earlier commit picked it up.
//! - [`Keep::ForAgent`] — written on the agent's behalf (a note it asked kage
//!   to keep, a new agent's skeleton, a mirrored memory file). It is new
//!   material. The nightly mirror commits the files it writes. Other uncommitted
//!   material can wake the agent and be committed for it after the turn.
//!
//! Paths under `memory/` are built from these entries only. A test scans the
//! rest of `src/` and fails when one is built by hand, so a new file kage
//! writes has to be added here, with its kind, before it can be written.

use std::path::{Path, PathBuf};

/// What version control should do with a file kage writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    /// kage commits it itself; never counts as new material.
    Record,
    /// Never tracked: excluded locally and untracked when found tracked.
    Scratch,
    /// The agent's material, written by kage on its behalf.
    ForAgent,
}

/// One file (or folder, or `*` pattern) kage writes inside an agent repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepoFile {
    /// Repo-relative, `/`-separated. A folder entry covers everything under
    /// it; within one path component `*` matches anything, `#` digits.
    pub rel: &'static str,
    /// What version control does with it.
    pub keep: Keep,
}

impl RepoFile {
    /// Absolute path of a fixed (non-pattern) entry inside `repo`.
    pub fn path(&self, repo: &Path) -> PathBuf {
        debug_assert!(!self.rel.contains(['*', '#']), "pattern entries have their own builders");
        self.rel.split('/').fold(repo.to_path_buf(), |p, part| p.join(part))
    }

    /// Whether repo-relative `rel` is this entry, lies under this folder
    /// entry, or matches this pattern.
    pub fn covers(&self, rel: &str) -> bool {
        if self.rel.contains(['*', '#']) {
            let want: Vec<&str> = self.rel.split('/').collect();
            let got: Vec<&str> = rel.split('/').collect();
            want.len() == got.len() && want.iter().zip(&got).all(|(w, g)| component_matches(w, g))
        } else {
            rel == self.rel
                || rel
                    .strip_prefix(self.rel)
                    .is_some_and(|rest| rest.starts_with('/'))
        }
    }
}

/// Within a single component: `*` is any run of characters (possibly
/// empty), `#` one or more ASCII digits.
fn component_matches(pattern: &str, text: &str) -> bool {
    fn go(p: &[u8], t: &[u8]) -> bool {
        match p.split_first() {
            None => t.is_empty(),
            Some((b'*', rest)) => (0..=t.len()).any(|i| go(rest, &t[i..])),
            Some((b'#', rest)) => (1..=t.len())
                .take_while(|&i| t[i - 1].is_ascii_digit())
                .any(|i| go(rest, &t[i..])),
            Some((c, rest)) => t.first() == Some(c) && go(rest, &t[1..]),
        }
    }
    go(pattern.as_bytes(), text.as_bytes())
}

// --- Record ------------------------------------------------------------

/// Every turn, verbatim — the deepest memory layer, kept for tracing back.
pub const CONVERSATION_LOG: RepoFile = RepoFile { rel: "memory/conversation-log.jsonl", keep: Keep::Record };
/// Markdown call transcripts, including multiple calls within one minute.
pub const CALL_TRANSCRIPTS: RepoFile = RepoFile { rel: "memory/calls/#-#-#-#*.md", keep: Keep::Record };
/// Monthly archives the nightly rotation moves old log lines into. Only these
/// files: anything else an agent keeps under `memory/archive` is its own.
pub const LOG_ARCHIVE: RepoFile = RepoFile { rel: "memory/archive/conversation-log-*.jsonl", keep: Keep::Record };
/// One brief per stage of a multi-stage scheduled job.
pub const STAGE_BRIEFS: RepoFile = RepoFile { rel: "memory/briefs/*/*-stage#.md", keep: Keep::Record };
/// HTML rendering of a scheduled job's report.
pub const HTML_REPORTS: RepoFile = RepoFile { rel: "memory/briefs/*/*-report.html", keep: Keep::Record };
/// Consolidated summary of older turns.
pub const ROLLING_SUMMARY: RepoFile = RepoFile { rel: "memory/rolling-summary.md", keep: Keep::Record };

// --- Scratch -----------------------------------------------------------

/// Notices for the agent's next turn; read once, then deleted.
pub const PENDING_NOTICES: RepoFile = RepoFile { rel: "memory/briefs/.pending-notices", keep: Keep::Scratch };
/// Rotations not yet sedimented; cleared after a successful nightly turn.
pub const PENDING_DISTILL: RepoFile = RepoFile { rel: "memory/archive/.pending-distill.json", keep: Keep::Scratch };
/// Files the nightly maintenance declined to commit, so they are reported once.
pub const MAINTENANCE_STUCK: RepoFile = RepoFile { rel: "memory/archive/.maintenance-stuck.json", keep: Keep::Scratch };
/// How far the last completed nightly tidy reached, and the conversation
/// still owed one. Kept with the repo so it follows a renamed or moved agent.
pub const TIDY_RECORD: RepoFile = RepoFile { rel: "memory/archive/.nightly-tidy.json", keep: Keep::Scratch };
/// A nightly turn's request to keep commits off the remote, in force until a
/// later tidy drops it or nothing is left to push.
pub const PUSH_HOLD: RepoFile = RepoFile { rel: "memory/archive/.nightly-push-hold.json", keep: Keep::Scratch };
/// The rotation's temporary copy of the live log, renamed over it.
pub const LOG_ROTATE_TMP: RepoFile = RepoFile { rel: "memory/conversation-log.jsonl.rotate.tmp", keep: Keep::Scratch };
/// The rolling summary's temporary copy, renamed over it.
pub const ROLLING_SUMMARY_TMP: RepoFile = RepoFile { rel: "memory/.rolling-summary.md.tmp", keep: Keep::Scratch };
/// Says the Codex CLI has a session to resume for this repo.
pub const CODEX_SESSION_MARKER: RepoFile = RepoFile { rel: ".codex-session-marker", keep: Keep::Scratch };
/// Old Claude CLI session marker; only ever deleted now.
pub const LEGACY_CLAUDE_SESSION_MARKER: RepoFile = RepoFile { rel: ".claude-session-marker", keep: Keep::Scratch };

// --- ForAgent ----------------------------------------------------------

/// Per-agent decisions about stray words at paragraph or sentence starts.
pub const STRAY_TOKENS: RepoFile = RepoFile { rel: "memory/stray-words.txt", keep: Keep::ForAgent };

/// Notes the agent asked kage to keep, one file per day, for it to file away.
pub const DAILY_NOTES: RepoFile = RepoFile { rel: "memory/notes-*.md", keep: Keep::ForAgent };
/// The `memory/` folder itself, created for a new agent (scaffold, promote)
/// and holding entries written at the agent's request.
pub const MEMORY_DIR: RepoFile = RepoFile { rel: "memory", keep: Keep::ForAgent };
/// Assistant memory mirrored into the main agent's repo for it to review.
pub const ASSISTANT_MIRROR: RepoFile = RepoFile { rel: "ai-auto-memory", keep: Keep::ForAgent };

/// The whole list. Order is irrelevant; every entry appears once.
pub const ALL: &[RepoFile] = &[
    CONVERSATION_LOG,
    CALL_TRANSCRIPTS,
    LOG_ARCHIVE,
    STAGE_BRIEFS,
    HTML_REPORTS,
    ROLLING_SUMMARY,
    PENDING_NOTICES,
    PENDING_DISTILL,
    MAINTENANCE_STUCK,
    TIDY_RECORD,
    PUSH_HOLD,
    LOG_ROTATE_TMP,
    ROLLING_SUMMARY_TMP,
    CODEX_SESSION_MARKER,
    LEGACY_CLAUDE_SESSION_MARKER,
    STRAY_TOKENS,
    DAILY_NOTES,
    MEMORY_DIR,
    ASSISTANT_MIRROR,
];

/// Scratch entries take precedence: a scratch file inside a record folder
/// (the markers under `memory/archive`) is scratch.
pub fn is_scratch(rel: &str) -> bool {
    ALL.iter().any(|f| f.keep == Keep::Scratch && f.covers(rel))
}

/// A file kage commits itself.
pub fn is_record(rel: &str) -> bool {
    !is_scratch(rel) && ALL.iter().any(|f| f.keep == Keep::Record && f.covers(rel))
}

/// A record that matches by pattern rather than by name: something an agent
/// can also write (an ordinary job named `…-stage1` reports to a file that
/// looks like a stage brief), so it is not trusted on its name alone.
pub fn is_pattern_record(rel: &str) -> bool {
    !is_scratch(rel)
        && ALL
            .iter()
            .any(|f| f.keep == Keep::Record && f.rel.contains(['*', '#']) && f.covers(rel))
}

/// Whether `rel` is exactly a name log rotation produces for its monthly
/// archive (`conversation-log-YYYY-MM.jsonl` under the archive folder), not
/// merely something that matches the archive pattern.
pub fn is_rotated_log_archive(rel: &str) -> bool {
    if !LOG_ARCHIVE.covers(rel) {
        return false;
    }
    let name = rel.rsplit('/').next().unwrap_or_default();
    let Some(month) = name
        .strip_prefix("conversation-log-")
        .and_then(|m| m.strip_suffix(".jsonl"))
    else {
        return false;
    };
    let b = month.as_bytes();
    b.len() == 7
        && b[4] == b'-'
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[5..].iter().all(u8::is_ascii_digit)
}

/// Lines for `.git/info/exclude`, one per scratch entry, anchored at the repo
/// root.
pub fn exclude_lines() -> Vec<String> {
    ALL.iter()
        .filter(|f| f.keep == Keep::Scratch)
        .map(|f| format!("/{}", f.rel))
        .collect()
}

/// Repo-relative paths of the scratch entries (all fixed), for `git ls-tree`
/// and `git rm --cached`.
pub fn scratch_paths() -> Vec<&'static str> {
    ALL.iter().filter(|f| f.keep == Keep::Scratch).map(|f| f.rel).collect()
}

/// `memory/` of `repo`.
pub fn memory_dir(repo: &Path) -> PathBuf {
    MEMORY_DIR.path(repo)
}

/// `memory/notes-<day>.md` ([`DAILY_NOTES`]).
pub fn daily_notes(repo: &Path, day: &str) -> PathBuf {
    memory_dir(repo).join(format!("notes-{day}.md"))
}

/// Repo-relative path of a file in the per-day briefs folder. The agent
/// writes its own report there; kage writes [`STAGE_BRIEFS`] and
/// [`HTML_REPORTS`] beside it.
pub fn brief_rel(date: &str, file: &str) -> String {
    format!("{}/briefs/{date}/{file}", MEMORY_DIR.rel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_conversation_log_is_kept_not_ignored() {
        // The log is the deepest memory layer: ignoring it would throw away the
        // history it exists to keep.
        assert_eq!(CONVERSATION_LOG.keep, Keep::Record);
        assert!(is_record("memory/conversation-log.jsonl"));
        assert!(is_record("memory/archive/conversation-log-2026-11.jsonl"));
        assert!(!exclude_lines().iter().any(|l| l.ends_with("conversation-log.jsonl")));
    }

    #[test]
    fn markers_and_temporary_files_are_scratch() {
        for rel in [
            "memory/briefs/.pending-notices",
            "memory/archive/.pending-distill.json",
            "memory/archive/.maintenance-stuck.json",
            "memory/archive/.nightly-tidy.json",
            "memory/archive/.nightly-push-hold.json",
            "memory/conversation-log.jsonl.rotate.tmp",
            "memory/.rolling-summary.md.tmp",
            ".codex-session-marker",
            ".claude-session-marker",
        ] {
            assert!(is_scratch(rel), "{rel}");
            assert!(!is_record(rel), "scratch wins over the folder it sits in: {rel}");
            assert!(exclude_lines().contains(&format!("/{rel}")), "{rel}");
        }
    }

    #[test]
    fn kage_written_briefs_are_records_but_the_agents_own_are_not() {
        assert!(is_record("memory/briefs/2026-11-29/0830-早報-stage2.md"));
        assert!(is_record("memory/briefs/2026-11-29/0830-早報-report.html"));
        assert!(!is_record("memory/briefs/2026-11-29/0830-早報.md"));
        // An ordinary job whose name happens to end in "-stage".
        assert!(!is_record("memory/briefs/2026-11-29/0830-review-stage.md"));
        assert!(!is_record("memory/briefs/INDEX.md"));
    }

    #[test]
    fn only_the_pattern_records_are_checked_by_content() {
        assert!(is_pattern_record("memory/briefs/2026-11-29/0830-x-stage1.md"));
        assert!(is_pattern_record("memory/briefs/2026-11-29/0830-x-report.html"));
        assert!(is_pattern_record("memory/archive/conversation-log-2026-11.jsonl"));
        assert!(!is_pattern_record("memory/conversation-log.jsonl"));
        assert!(!is_pattern_record("memory/rolling-summary.md"));
        assert!(!is_pattern_record("memory/briefs/2026-11-29/0830-plain.md"));
    }

    #[test]
    fn the_agents_material_is_neither() {
        for rel in ["memory/notes-2026-11-29.md", "TLDR.md", "memory/TLDR-draft.md", "ai-auto-memory/a.md"] {
            assert!(!is_record(rel) && !is_scratch(rel), "{rel}");
        }
        assert_eq!(DAILY_NOTES.keep, Keep::ForAgent);
        assert!(DAILY_NOTES.covers("memory/notes-2026-11-29.md"));
        assert!(!DAILY_NOTES.covers("memory/sub/notes-2026-11-29.md"));
    }

    #[test]
    fn a_folder_entry_covers_its_contents_not_its_neighbours() {
        assert!(ASSISTANT_MIRROR.covers("ai-auto-memory"));
        assert!(ASSISTANT_MIRROR.covers("ai-auto-memory/x.md"));
        assert!(!ASSISTANT_MIRROR.covers("ai-auto-memory-old/x.md"));
    }

    /// Only the rotated logs in `memory/archive` are kage's: whatever else an
    /// agent keeps there goes through the leftover checks, content included.
    #[test]
    fn the_archive_folder_is_not_swept_whole() {
        assert!(is_record("memory/archive/conversation-log-2026-11.jsonl"));
        assert!(!is_record("memory/archive/debug.md"));
        assert!(!is_record("memory/archive/notes/notes-2026-11-28.md"));
    }

    #[test]
    fn patterns_stay_inside_one_component() {
        assert!(component_matches("*-stage#.md", "0830-a-stage1.md"));
        assert!(component_matches("*-stage#.md", "0830-a-stage12.md"));
        assert!(!component_matches("*-stage#.md", "0830-a-stage.md"));
        assert!(!component_matches("*-stage#.md", "0830-a-stagex.md"));
        assert!(!component_matches("*-stage#.md", "0830-a.md"));
        assert!(component_matches("notes-*.md", "notes-.md"));
        assert!(!component_matches("notes-*.md", "notes-x.mdx"));
    }

    #[test]
    fn builders_land_where_the_entries_say() {
        let repo = Path::new("/r");
        assert_eq!(PENDING_NOTICES.path(repo), Path::new("/r/memory/briefs/.pending-notices"));
        assert_eq!(daily_notes(repo, "2026-11-29"), Path::new("/r/memory/notes-2026-11-29.md"));
        assert!(DAILY_NOTES.covers("memory/notes-2026-11-29.md"));
        let b = brief_rel("2026-11-29", "0830-a-stage1.md");
        assert_eq!(b, "memory/briefs/2026-11-29/0830-a-stage1.md");
        assert!(STAGE_BRIEFS.covers(&b));
    }

    #[test]
    fn every_entry_is_listed_once() {
        for (i, a) in ALL.iter().enumerate() {
            for b in &ALL[i + 1..] {
                assert_ne!(a.rel, b.rel);
            }
        }
    }

    /// Outside this file, nothing builds a path under `memory/` by hand, and
    /// nothing spells out a listed file's name: every path kage writes into an
    /// agent repo comes from an entry above, so it has a kind.
    #[test]
    fn paths_into_agent_repos_come_from_this_list() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let me = root.join("kokoro").join("repo_files.rs");
        // Any string literal that is, or starts with, the memory folder.
        let mut needles: Vec<String> = vec![format!("\"{}\"", "memory"), format!("\"{}/", "memory")];
        for f in ALL.iter().filter(|f| f.keep != Keep::ForAgent && !f.rel.contains(['*', '#'])) {
            let leaf = f.rel.rsplit('/').next().unwrap();
            // Folder names ("archive") are too common to search for alone.
            if leaf.contains('.') {
                needles.push(format!("join(\"{leaf}\")"));
            }
            needles.push(format!("\"{}\"", f.rel));
            if leaf.starts_with('.') {
                needles.push(format!("\"{leaf}\""));
            }
        }
        let mut bad = Vec::new();
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            for e in std::fs::read_dir(&dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                if p.extension().and_then(|x| x.to_str()) != Some("rs") || p == me {
                    continue;
                }
                let src = std::fs::read_to_string(&p).unwrap();
                let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
                for (n, line) in body.lines().enumerate() {
                    // Whitespace out, so `join( "memory" )` does not slip by.
                    let code: String = line
                        .split("//")
                        .next()
                        .unwrap_or("")
                        .chars()
                        .filter(|c| !c.is_whitespace())
                        .collect();
                    for needle in &needles {
                        if code.contains(needle.as_str()) {
                            bad.push(format!("{}:{}: {}", p.display(), n + 1, line.trim()));
                        }
                    }
                }
            }
        }
        assert!(
            bad.is_empty(),
            "build these from src/kokoro/repo_files.rs (add an entry if the file is new):\n{}",
            bad.join("\n")
        );
    }
}
