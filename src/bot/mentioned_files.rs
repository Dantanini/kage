
use std::path::{Path, PathBuf};

/// Never attach anything bigger than this. Telegram allows 50 MB, but a file
/// this size in a chat reply is a mistake rather than an answer.
pub const MAX_ATTACH_BYTES: u64 = 5 * 1024 * 1024;

/// At most this many auto-detected files per reply.
///
/// A reply that lists a directory's worth of paths is describing its work, not
/// handing over an answer, and turning that into eight uploads helps nobody.
pub const MAX_AUTO_ATTACH: usize = 3;

pub fn reports_root_for(repo: &Path) -> Option<PathBuf> {
    let name = repo.file_name()?;
    let parent = repo.parent()?;
    let data_dir = if parent.file_name().is_some_and(|f| f == "agents") {
        parent.parent()?
    } else {
        parent
    };
    Some(data_dir.join("reports").join(name))
}

/// [`mentioned`] over several allowed roots, sharing one attach budget.
///
/// Roots are tried in order for every token; the first root that contains
/// the file wins. Everything outside every root is still dropped.
pub fn mentioned_in(text: &str, roots: &[&Path]) -> Vec<PathBuf> {
    let canon: Vec<PathBuf> = roots.iter().filter_map(|r| r.canonicalize().ok()).collect();
    let mut out: Vec<PathBuf> = Vec::new();
    for token in candidates(text) {
        if out.len() >= MAX_AUTO_ATTACH {
            break;
        }
        for root in &canon {
            if let Some(p) = resolve_inside(&token, root) {
                if !out.contains(&p) {
                    out.push(p);
                }
                break;
            }
        }
    }
    out
}

pub fn mentioned(text: &str, repo: &Path) -> Vec<PathBuf> {
    mentioned_in(text, &[repo])
}

/// Pull path-shaped tokens out of prose.
///
/// Splitting on whitespace alone is not enough: the surrounding text is
/// Chinese, so a path routinely arrives as 「已寫入 memory/briefs/x.md，內容是…」
/// with no space before the comma, and often wrapped in backticks or 「」.
fn candidates(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>' | '，' | '。' | '、'
                    | '；' | '：' | '「' | '」' | '（' | '）' | '？' | '！' | '*'
            )
    }) {
        // Trailing ASCII punctuation is sentence, not filename.
        let t = raw.trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?'));
        if looks_like_path(t) {
            out.push(t.to_string());
        }
    }
    out
}

/// A token worth trying to resolve.
///
/// Requires an extension, because that is what separates `memory/briefs/x.md`
/// from a bare directory name or an ordinary sentence containing a slash. A
/// bare `TLDR.md` with no slash counts too — agents name their layer files that
/// way constantly.
fn looks_like_path(t: &str) -> bool {
    if t.is_empty() || t.len() > 512 {
        return false;
    }
    let last = t.rsplit('/').next().unwrap_or(t);
    match last.rsplit_once('.') {
        // An extension of 1-8 ASCII alphanumerics, and a non-empty stem.
        Some((stem, ext)) => {
            !stem.is_empty()
                && !ext.is_empty()
                && ext.len() <= 8
                && ext.chars().all(|c| c.is_ascii_alphanumeric())
        }
        None => false,
    }
}

/// Resolve `token` against `root` and confirm it is a sendable file inside it.
fn resolve_inside(token: &str, root: &Path) -> Option<PathBuf> {
    let raw = Path::new(token.strip_prefix("./").unwrap_or(token));
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        root.join(raw)
    };
    // canonicalize resolves `..` and symlinks, so containment is decided by
    // where the path really lands, not by what it claims to be.
    //
    // `strip_prefix` IS the containment check — it fails for anything outside
    // `root`, and its success is what makes the remainder a repo-relative path.
    // An earlier draft had a separate `starts_with` as well; mutation testing
    // showed the redundancy hid a fake guard, because deleting either one left
    // the other silently enforcing containment and every test stayed green.
    let real = joined.canonicalize().ok()?;
    let relative = real.strip_prefix(root).ok()?;

    // Hidden at any level below the root: .git/, .env, .ttsenv/.
    if relative
        .components()
        .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
    {
        return None;
    }
    let meta = std::fs::metadata(&real).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_ATTACH_BYTES {
        return None;
    }
    Some(real)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory/briefs")).unwrap();
        std::fs::write(d.path().join("memory/briefs/2026-08-27.md"), "本文").unwrap();
        std::fs::write(d.path().join("TLDR.md"), "層一").unwrap();
        d
    }

    #[test]
    fn a_path_in_chinese_prose_is_found() {
        let d = repo();
        // No space before the comma — this is how the agents actually write.
        let t = "已寫入 memory/briefs/2026-08-27.md，細節在裡面。";
        let got = mentioned(t, d.path());
        assert_eq!(got.len(), 1, "got: {got:?}");
        assert!(got[0].ends_with("memory/briefs/2026-08-27.md"));
    }

    #[test]
    fn backticks_and_corner_brackets_do_not_hide_it() {
        let d = repo();
        assert_eq!(mentioned("報告在 `TLDR.md` 裡", d.path()).len(), 1);
        assert_eq!(mentioned("報告在「TLDR.md」裡", d.path()).len(), 1);
        assert_eq!(mentioned("see ./TLDR.md", d.path()).len(), 1);
    }

    /// The whole point: the acknowledgement that used to arrive alone.
    #[test]
    fn the_bare_acknowledgement_now_carries_the_file() {
        let d = repo();
        let got = mentioned("已經記錄在 memory/briefs/2026-08-27.md 了", d.path());
        assert_eq!(got.len(), 1, "this is the reply he keeps getting: {got:?}");
    }

    #[test]
    fn a_file_that_does_not_exist_is_ignored() {
        let d = repo();
        assert!(mentioned("寫進 memory/briefs/nope.md 了", d.path()).is_empty());
    }

    /// Model output is not trusted input. These must never resolve.
    #[test]
    fn nothing_outside_the_repo_can_be_attached() {
        let d = repo();
        let outside = d.path().parent().unwrap().join("secret.md");
        std::fs::write(&outside, "另一個 agent 的東西").unwrap();

        for t in [
            "/etc/passwd",
            "../secret.md",
            "memory/../../secret.md",
            "/tmp/demo-user/.claude/.credentials.json",
            &outside.display().to_string(),
        ] {
            assert!(
                mentioned(&format!("看 {t}"), d.path()).is_empty(),
                "escaped the repo via: {t}"
            );
        }
    }

    /// A symlink is a path that lies about where it goes. canonicalize is what
    /// makes the containment check true rather than plausible.
    #[cfg(unix)]
    #[test]
    fn a_symlink_pointing_out_of_the_repo_is_refused() {
        let d = repo();
        let outside = d.path().parent().unwrap().join("escape-target.md");
        std::fs::write(&outside, "機密").unwrap();
        std::os::unix::fs::symlink(&outside, d.path().join("innocent.md")).unwrap();
        assert!(
            mentioned("附上 innocent.md", d.path()).is_empty(),
            "a symlink out of the repo must not be sendable"
        );
    }

    /// Hidden files, using names that survive the path-shape filter.
    ///
    /// The first version of this test used `.env` and `.git/config`, and passed
    /// with the hidden-file rule deleted — neither has a stem-plus-extension so
    /// neither ever reached it. These do.
    #[test]
    fn dotfiles_are_out_of_reach() {
        let d = repo();
        std::fs::create_dir_all(d.path().join(".git")).unwrap();
        std::fs::write(d.path().join(".git/config.toml"), "x").unwrap();
        std::fs::create_dir_all(d.path().join(".ttsenv/lib")).unwrap();
        std::fs::write(d.path().join(".ttsenv/lib/notes.md"), "x").unwrap();
        std::fs::write(d.path().join(".secret.md"), "x").unwrap();

        assert!(mentioned("見 .git/config.toml", d.path()).is_empty());
        assert!(
            mentioned("見 .ttsenv/lib/notes.md", d.path()).is_empty(),
            "the 551MB venv must stay unreachable"
        );
        assert!(mentioned("見 .secret.md", d.path()).is_empty());
    }

    #[test]
    fn oversized_and_empty_files_are_skipped() {
        let d = repo();
        std::fs::write(d.path().join("empty.md"), "").unwrap();
        std::fs::write(d.path().join("huge.md"), vec![b'x'; (MAX_ATTACH_BYTES + 1) as usize])
            .unwrap();
        assert!(mentioned("見 empty.md", d.path()).is_empty(), "nothing to send");
        assert!(mentioned("見 huge.md", d.path()).is_empty(), "too big for a chat reply");
    }

    #[test]
    fn ordinary_prose_is_not_mistaken_for_a_path() {
        let d = repo();
        for t in [
            "今天收盤 3,224 點",
            "他說 10/20 之間",
            "見 https://example.com/a",
            "比例是 1/3",
        ] {
            assert!(mentioned(t, d.path()).is_empty(), "false positive on: {t}");
        }
    }

    #[test]
    fn repeats_are_sent_once_and_the_count_is_capped() {
        let d = repo();
        let twice = "TLDR.md 跟 TLDR.md";
        assert_eq!(mentioned(twice, d.path()).len(), 1);

        for i in 0..6 {
            std::fs::write(d.path().join(format!("f{i}.md")), "x").unwrap();
        }
        let many = (0..6).map(|i| format!("f{i}.md")).collect::<Vec<_>>().join(" ");
        assert_eq!(mentioned(&many, d.path()).len(), MAX_AUTO_ATTACH);
    }

    #[test]
    fn a_missing_repo_yields_nothing_rather_than_panicking() {
        assert!(mentioned("TLDR.md", Path::new("/nonexistent/repo")).is_empty());
    }
}

#[cfg(test)]
mod reports_root_tests {
    use super::*;

    #[test]
    fn reports_root_maps_agents_and_data_dir_repos() {
        assert_eq!(
            reports_root_for(Path::new("/data/agents/小綠隊")),
            Some(PathBuf::from("/data/reports/小綠隊"))
        );
        assert_eq!(
            reports_root_for(Path::new("/data/kokoro")),
            Some(PathBuf::from("/data/reports/kokoro"))
        );
    }

    #[test]
    fn a_file_in_the_reports_dir_is_within_reach() {
        let data = tempfile::tempdir().unwrap();
        let repo = data.path().join("agents").join("小綠隊");
        let reports = data.path().join("reports").join("小綠隊");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&reports).unwrap();
        std::fs::write(reports.join("測試.html"), "<html>").unwrap();

        let text = format!("檔案在 {}，請查收", reports.join("測試.html").display());
        let roots_owned = reports_root_for(&repo).unwrap();
        let roots: Vec<&Path> = vec![repo.as_path(), roots_owned.as_path()];
        let got = mentioned_in(&text, &roots);
        assert_eq!(got.len(), 1, "the report file must be attachable: {got:?}");
    }

    #[test]
    fn another_agents_reports_dir_stays_out_of_reach() {
        let data = tempfile::tempdir().unwrap();
        let repo = data.path().join("agents").join("小綠隊");
        let theirs = data.path().join("reports").join("財務");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&theirs).unwrap();
        std::fs::write(theirs.join("機密.html"), "<html>").unwrap();

        let text = format!("看看 {}", theirs.join("機密.html").display());
        let mine = reports_root_for(&repo).unwrap();
        let roots: Vec<&Path> = vec![repo.as_path(), mine.as_path()];
        assert!(
            mentioned_in(&text, &roots).is_empty(),
            "containment must not widen past the agent's own reports dir"
        );
    }
}
