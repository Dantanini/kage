
use std::path::{Path, PathBuf};

/// A `SKILL.md` kage will not load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MisplacedSkill {
    /// Path relative to the agent repo, e.g. `.claude/skills/foo/SKILL.md`.
    pub relative: PathBuf,
}

const SKIP: &[&str] = &[
    ".git", "out", "node_modules", ".ttsenv", ".venv", "venv", "target",
    "generated", "generated_images", "archive",
];

/// How deep to look. `.claude/skills/<name>/SKILL.md` is 4 components, so 5 is
/// one level of slack and still cheap.
const MAX_DEPTH: usize = 5;

/// Every `SKILL.md` in `repo` that is **not** under `<repo>/skills/` and has
/// not been justified with `model_specific:`.
pub fn find_misplaced(repo: &Path) -> Vec<MisplacedSkill> {
    let mut out = Vec::new();
    walk(repo, repo, 0, &mut out);
    out.sort_by(|a, b| a.relative.cmp(&b.relative));
    out
}

fn walk(root: &Path, dir: &Path, depth: usize, out: &mut Vec<MisplacedSkill>) {
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        let name = e.file_name();
        let name = name.to_string_lossy();
        if p.is_dir() {
            if SKIP.contains(&name.as_ref()) {
                continue;
            }
            walk(root, &p, depth + 1, out);
        } else if name == "SKILL.md" {
            let Ok(rel) = p.strip_prefix(root) else { continue };
            // The one right place.
            if rel.components().next().map(|c| c.as_os_str() == "skills") == Some(true) {
                continue;
            }
            if is_justified(&p) {
                continue;
            }
            out.push(MisplacedSkill { relative: rel.to_path_buf() });
        }
    }
}

/// Whether the file declares itself CLI-specific on purpose.
fn is_justified(path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else { return false };
    raw.lines()
        .take(20)
        .any(|l| l.trim_start().starts_with("model_specific:") && l.split_once(':').is_some_and(|(_, v)| !v.trim().is_empty()))
}

/// What to tell the agent when something is in the wrong place.
///
/// Phrased as a question, not an order. The agent may be right — it is the one
/// that knows whether the skill needs a tool only its current CLI has — and an
/// instruction that assumes it is wrong produces compliance rather than an
/// answer.
pub fn wake_prompt(found: &[MisplacedSkill]) -> String {
    let mut s = String::from(
        "夜間掃描發現你的 repo 裡有 SKILL.md 放在 kage 讀不到的位置。\n\n\
         kage 只會載入 `<你的 repo>/skills/<名字>/SKILL.md`。放在別的地方\
         （例如 `.claude/skills/`）的，換一個模型／CLI 就會安靜地消失——\
         不會報錯，只會變成你不再做那件事。\n\n\
         這些：\n",
    );
    for m in found {
        s.push_str(&format!("- {}\n", m.relative.display()));
    }
    s.push_str(
        "\n請你判斷，兩條路選一條：\n\
         1. **搬到 `skills/` 底下**（大多數情況是這條）。搬完 commit。\n\
         2. **它真的只有你現在這個 CLI 才能用**（用到該 CLI 專屬的功能）——\
         那就留著，但在它的 frontmatter 加一行 `model_specific: <一句話理由>`，\
         之後這個掃描就不會再問你。\n\n\
         **不要為了安靜而亂搬，也不要為了省事就標 model_specific。**\
         回報你選了哪一條、為什麼。",
    );
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    const OK: &str = "---\nname: x\ndescription: y\n---\n";

    #[test]
    fn a_skill_in_the_right_place_is_not_reported() {
        let d = tempfile::tempdir().unwrap();
        skill(d.path(), "skills/daily/SKILL.md", OK);
        assert!(find_misplaced(d.path()).is_empty());
    }

    /// The case that exists today: `kokoro/.claude/skills/course-notes/`.
    #[test]
    fn a_skill_under_a_cli_specific_folder_is_reported() {
        let d = tempfile::tempdir().unwrap();
        skill(d.path(), ".claude/skills/course-notes/SKILL.md", OK);
        let got = find_misplaced(d.path());
        assert_eq!(got.len(), 1, "got: {got:?}");
        assert!(got[0].relative.to_string_lossy().contains("course-notes"));
    }

    /// The escape hatch has to work, or agents learn to hide from the check.
    #[test]
    fn a_justified_skill_is_left_alone() {
        let d = tempfile::tempdir().unwrap();
        skill(
            d.path(),
            ".claude/skills/hooks/SKILL.md",
            "---\nname: hooks\ndescription: y\nmodel_specific: 只有 Claude Code 有 hooks\n---\n",
        );
        assert!(find_misplaced(d.path()).is_empty());
    }

    /// An empty justification is not a justification.
    #[test]
    fn a_blank_model_specific_does_not_silence_it() {
        let d = tempfile::tempdir().unwrap();
        skill(
            d.path(),
            ".codex/skills/x/SKILL.md",
            "---\nname: x\ndescription: y\nmodel_specific:\n---\n",
        );
        assert_eq!(find_misplaced(d.path()).len(), 1);
    }

    /// A nightly walk that descends into 5 GB of video renders is a nightly
    /// walk that gets switched off.
    #[test]
    fn heavy_and_irrelevant_directories_are_skipped() {
        let d = tempfile::tempdir().unwrap();
        for bad in [
            "out/render04/SKILL.md",
            ".git/hooks/SKILL.md",
            ".ttsenv/lib/SKILL.md",
            "node_modules/pkg/SKILL.md",
            "target/debug/SKILL.md",
        ] {
            skill(d.path(), bad, OK);
        }
        assert!(find_misplaced(d.path()).is_empty(), "{:?}", find_misplaced(d.path()));
    }

    #[test]
    fn the_walk_is_depth_bounded() {
        let d = tempfile::tempdir().unwrap();
        skill(d.path(), "a/b/c/d/e/f/g/SKILL.md", OK);
        assert!(find_misplaced(d.path()).is_empty(), "too deep to be a skill layout");
    }

    #[test]
    fn a_missing_repo_is_not_a_panic() {
        assert!(find_misplaced(Path::new("/nonexistent/repo")).is_empty());
    }

    /// It has to say what happens if nothing is done — "it disappears silently"
    /// is the entire reason this check exists.
    #[test]
    fn the_prompt_explains_the_cost_and_offers_both_answers() {
        let p = wake_prompt(&[MisplacedSkill {
            relative: PathBuf::from(".claude/skills/course-notes/SKILL.md"),
        }]);
        assert!(p.contains("course-notes"), "name the file: {p}");
        assert!(p.contains("安靜地消失"), "say what the cost is: {p}");
        assert!(p.contains("model_specific:"), "the escape hatch must be offered: {p}");
        assert!(
            p.contains("不要為了省事就標 model_specific"),
            "…and it must not read as the easy way out: {p}"
        );
    }
}
