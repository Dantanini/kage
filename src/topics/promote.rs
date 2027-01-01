
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time::timeout;

use super::{NOTES_FILE, TOPICS_DIR};

/// Default 4-minute timeout for the claude summarisation call.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(240);

/// Filename of the plan written by Phase A and consumed by Phase B.
pub const PLAN_FILE: &str = "promote-plan.yaml";

/// Marker the Phase B prompt asks claude to use at the start of each
/// per-file content block. Picked to be unlikely to collide with content.
pub const FILE_MARKER: &str = "<<<FILE:";
/// Marker the Phase B prompt asks claude to use after the file path.
pub const FILE_MARKER_END: &str = ">>>";

/// One file the supervisor proposes to create under `agents/<name>/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanFile {
    pub path: String,
    /// One-line description of what the file will contain. In the user's
    /// language so Owner can scan and confirm without context-switching.
    pub description: String,
}

/// Phase A output — the structure the supervisor wants to create.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanProposal {
    /// Topic being promoted (= future agent name).
    pub topic: String,
    /// Files the supervisor proposes to create. Order matters only for
    /// display; Phase B writes them all.
    pub files: Vec<PlanFile>,
}

/// Layer drafts produced by the legacy single-shot path. Kept so existing
/// callers keep compiling; new code should prefer the 2-phase flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerDrafts {
    /// L1 TLDR (~50 chars).
    pub tldr: String,
    /// L2 SUMMARY (~300-500 chars).
    pub summary: String,
    /// L3 CONTEXT (~3000 chars).
    pub context: String,
}

/// Outcome of a successful promote.
#[derive(Debug, Clone)]
pub struct PromoteResult {
    /// New agent directory (`<data_dir>/agents/<name>/`).
    pub agent_dir: PathBuf,
    /// Files actually written under `agent_dir` (relative paths).
    pub files_written: Vec<String>,
}

/// Errors during promotion.
#[derive(Debug, thiserror::Error)]
pub enum PromoteError {
    /// Source topic folder not found.
    #[error("topic folder not found: {0}")]
    TopicMissing(PathBuf),
    /// notes.md missing or empty — nothing to promote.
    #[error("notes.md missing or empty for topic {0:?}")]
    NotesEmpty(String),
    /// Phase B called but no promote-plan.yaml exists. Run Phase A first.
    #[error("no plan file at {0} — run plan_promote first")]
    PlanMissing(PathBuf),
    /// Destination agent folder already exists.
    #[error("agent folder already exists: {0}")]
    AgentExists(PathBuf),
    /// `claude` subprocess errored or timed out.
    #[error("claude subprocess failed: {0}")]
    ClaudeFailed(String),
    /// claude output did not match expected structure.
    #[error("claude output parse failed (output: {0:?})")]
    ParseFailed(String),
    /// YAML parse error on the plan file.
    #[error("plan yaml parse error: {0}")]
    PlanParse(#[from] serde_yaml::Error),
    /// Underlying IO error during file moves.
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
}

// ===== Phase A — plan_promote =====

/// Phase A: ask claude to propose a file structure for the new agent.
/// Persists to `topics/<name>/promote-plan.yaml` and returns it.
pub async fn plan_promote(
    data_dir: &Path,
    name: &str,
    claude_bin: Option<&Path>,
) -> Result<PlanProposal, PromoteError> {
    let src = data_dir.join(TOPICS_DIR).join(name);
    if !src.exists() {
        return Err(PromoteError::TopicMissing(src));
    }
    let notes_path = src.join(NOTES_FILE);
    if !notes_path.exists() {
        return Err(PromoteError::NotesEmpty(name.to_string()));
    }
    let notes = fs::read_to_string(&notes_path)?;
    if notes.trim().is_empty() {
        return Err(PromoteError::NotesEmpty(name.to_string()));
    }

    let raw = run_claude(
        claude_bin,
        &build_planning_prompt(name),
        &notes,
        "plan_promote",
    )
    .await?;

    let plan = parse_plan_yaml(&raw, name)?;
    write_plan(data_dir, name, &plan)?;
    Ok(plan)
}

/// Persist a (possibly user-edited) plan back to disk. Useful when the
/// admin UI lets Owner tweak descriptions before confirming.
pub fn write_plan(
    data_dir: &Path,
    name: &str,
    plan: &PlanProposal,
) -> Result<(), PromoteError> {
    let path = data_dir.join(TOPICS_DIR).join(name).join(PLAN_FILE);
    let yaml = serde_yaml::to_string(plan)?;
    fs::write(&path, yaml)?;
    Ok(())
}

/// Read an existing plan from `topics/<name>/promote-plan.yaml`.
pub fn read_plan(data_dir: &Path, name: &str) -> Result<PlanProposal, PromoteError> {
    let path = data_dir.join(TOPICS_DIR).join(name).join(PLAN_FILE);
    if !path.exists() {
        return Err(PromoteError::PlanMissing(path));
    }
    let raw = fs::read_to_string(&path)?;
    Ok(serde_yaml::from_str(&raw)?)
}

// ===== Phase B — execute_from_plan =====

/// Phase B: read the confirmed plan, ask claude to generate the file
/// contents, write them under `agents/<name>/`, and remove the topic.
pub async fn execute_from_plan(
    data_dir: &Path,
    name: &str,
    claude_bin: Option<&Path>,
) -> Result<PromoteResult, PromoteError> {
    let plan = read_plan(data_dir, name)?;

    let src = data_dir.join(TOPICS_DIR).join(name);
    if !src.exists() {
        return Err(PromoteError::TopicMissing(src));
    }
    let notes_path = src.join(NOTES_FILE);
    let notes = fs::read_to_string(&notes_path)?;

    let dst = data_dir.join("agents").join(name);
    if dst.exists() {
        return Err(PromoteError::AgentExists(dst));
    }

    let raw = run_claude(
        claude_bin,
        &build_execute_prompt(&plan),
        &notes,
        "execute_from_plan",
    )
    .await?;

    let files = parse_file_blocks(&raw)?;
    if files.is_empty() {
        return Err(PromoteError::ParseFailed(raw));
    }

    // Build the agent scaffold.
    fs::create_dir_all(&dst)?;
    let mut written = Vec::with_capacity(files.len());
    for (rel_path, content) in files {
        let full = dst.join(&rel_path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&full, content)?;
        written.push(rel_path);
    }

    // Default boundary.yaml + preserved notes — same defaults as the
    // legacy path, only added if the plan didn't already include them.
    let bnd = dst.join("boundary.yaml");
    if !bnd.exists() {
        fs::write(
            &bnd,
            "# Auto-generated by kage promote. Edit freely.\n\n\
             allowed_roles:\n  - owner\ncannot_share_with: []\n",
        )?;
        written.push("boundary.yaml".into());
    }
    let memory_dir = crate::kokoro::repo_files::memory_dir(&dst);
    fs::create_dir_all(&memory_dir)?;
    let preserved = memory_dir.join(NOTES_FILE);
    if !preserved.exists() {
        fs::copy(&notes_path, &preserved)?;
        written.push(format!("{}/{NOTES_FILE}", crate::kokoro::repo_files::MEMORY_DIR.rel));
    }

    // Remove the source folder last.
    fs::remove_dir_all(&src)?;

    Ok(PromoteResult {
        agent_dir: dst,
        files_written: written,
    })
}

// ===== Single-shot wrapper =====

/// Convenience: run Phase A then Phase B back-to-back. Used by tests and
/// non-interactive deployments. The interactive admin path calls
/// `plan_promote` and `execute_from_plan` separately so Owner can review
/// the plan before content generation.
pub async fn promote(
    data_dir: &Path,
    name: &str,
    claude_bin: Option<&Path>,
) -> Result<PromoteResult, PromoteError> {
    plan_promote(data_dir, name, claude_bin).await?;
    execute_from_plan(data_dir, name, claude_bin).await
}

// ===== Prompts =====

fn build_planning_prompt(topic_name: &str) -> String {
    format!(
        "You are the supervisor agent in the kage multi-agent memory \
         system. The user wants to promote an ephemeral topic named \
         {topic_name:?} into a permanent agent.\n\
         \n\
         Read the notes that follow and propose a FILE STRUCTURE for the \
         new agent — JUST file paths + a one-line description for each. \
         Do NOT write any content yet.\n\
         \n\
         Reply in EXACTLY this YAML, no fences, no prose before or after:\n\
         \n\
         topic: {topic_name}\n\
         files:\n\
         \\  - path: TLDR.md\n\
         \\    description: <one line in the user's language>\n\
         \\  - path: SUMMARY.md\n\
         \\    description: <one line>\n\
         \\  - path: CONTEXT.md\n\
         \\    description: <one line>\n\
         \\  - path: memory/<name>.md\n\
         \\    description: <one line>\n\
         \n\
         Constraints:\n\
         - Always include TLDR.md / SUMMARY.md / CONTEXT.md at the root.\n\
         - Memory / discussion / log files go under memory/.\n\
         - Filenames in the user's language, snake_case or kebab-case.\n\
         - Don't propose more than ~10 files. Be conservative; the user \n\
           will confirm before content is generated.\n",
    )
}

fn build_execute_prompt(plan: &PlanProposal) -> String {
    let mut s = String::with_capacity(2_048);
    s.push_str(&format!(
        "You are the supervisor agent in kage. The user has APPROVED \
         the following file structure for the new agent {topic:?}. Now \
         generate the FULL content for each file, drawing on the notes \
         that follow.\n\
         \n\
         Reply with one block per file using these exact markers:\n\
         \n\
         {marker} <path> {marker_end}\n\
         <full file content here>\n\
         \n\
         For example:\n\
         {marker} TLDR.md {marker_end}\n\
         (50-char one-liner)\n\
         {marker} SUMMARY.md {marker_end}\n\
         (300-500 char paragraph)\n\
         \n\
         Approved structure:\n",
        topic = plan.topic,
        marker = FILE_MARKER,
        marker_end = FILE_MARKER_END,
    ));
    for f in &plan.files {
        s.push_str(&format!("- {}: {}\n", f.path, f.description));
    }
    s.push_str(
        "\nRules:\n\
         - Generate content for every file in the approved list.\n\
         - Do NOT introduce new files.\n\
         - Do NOT skip files.\n\
         - File content can be markdown, plain text, or YAML — match what \n\
           the path suggests.\n\
         - No prose / explanation outside the file blocks.\n",
    );
    s
}

// ===== Subprocess wrapper =====

async fn run_claude(
    claude_bin: Option<&Path>,
    system_prompt: &str,
    user_input: &str,
    label: &str,
) -> Result<String, PromoteError> {
    let bin = claude_bin
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("claude"));

    let mut cmd = Command::new(&bin);
    cmd.arg("--print")
        .arg("--no-session-persistence")
        .arg("--input-format")
        .arg("text")
        .arg("--output-format")
        .arg("text")
        .arg("--system-prompt")
        .arg(system_prompt);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        PromoteError::ClaudeFailed(format!("[{label}] spawn {}: {e}", bin.display()))
    })?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(user_input.as_bytes())
            .await
            .map_err(|e| PromoteError::ClaudeFailed(format!("[{label}] write stdin: {e}")))?;
    }

    let output = match timeout(DEFAULT_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(PromoteError::ClaudeFailed(format!("[{label}] wait: {e}"))),
        Err(_) => return Err(PromoteError::ClaudeFailed(format!("[{label}] timed out"))),
    };

    if !output.status.success() {
        return Err(PromoteError::ClaudeFailed(format!(
            "[{label}] exit {}: {}",
            output.status.code().map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

// ===== Parsers =====

fn parse_plan_yaml(raw: &str, expected_topic: &str) -> Result<PlanProposal, PromoteError> {
    // Tolerate code fences and surrounding chatter — extract the topic:
    // line and slice from there.
    let trimmed = raw.trim();
    let body = if let Some(idx) = trimmed.find("topic:") {
        &trimmed[idx..]
    } else {
        return Err(PromoteError::ParseFailed(raw.to_string()));
    };
    // Stop at trailing fence if present.
    let body = body.split("```").next().unwrap_or(body);

    let plan: PlanProposal = serde_yaml::from_str(body)?;
    if plan.topic != expected_topic {
        return Err(PromoteError::ParseFailed(format!(
            "plan topic {:?} != expected {:?}",
            plan.topic, expected_topic
        )));
    }
    if plan.files.is_empty() {
        return Err(PromoteError::ParseFailed(format!(
            "plan has zero files: {raw:?}"
        )));
    }
    Ok(plan)
}

/// Parse multi-file output of the form
/// ```text
/// <<<FILE: TLDR.md >>>
/// some content
/// <<<FILE: SUMMARY.md >>>
/// other content
/// ```
/// Returns Vec<(path, content)>. Order is preserved from the input.
pub(crate) fn parse_file_blocks(raw: &str) -> Result<Vec<(String, String)>, PromoteError> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut cur_path: Option<String> = None;
    let mut cur_buf: String = String::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(FILE_MARKER) {
            if let Some(path) = rest.strip_suffix(FILE_MARKER_END) {
                // Flush previous block.
                if let Some(p) = cur_path.take() {
                    out.push((p, std::mem::take(&mut cur_buf).trim().to_string()));
                }
                cur_path = Some(path.trim().to_string());
                continue;
            }
        }
        if cur_path.is_some() {
            cur_buf.push_str(line);
            cur_buf.push('\n');
        }
    }
    if let Some(p) = cur_path.take() {
        out.push((p, cur_buf.trim().to_string()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn parse_plan_yaml_extracts_files() {
        let raw = "\
topic: travel_planning
files:
  - path: TLDR.md
    description: 行程與住宿安排狀態快速摘要
  - path: SUMMARY.md
    description: 過程紀錄與選擇理由
  - path: CONTEXT.md
    description: 完整確認信整理
  - path: memory/discussion-2026-01-02.md
    description: 重新評估後半段行程的討論紀錄
";
        let p = parse_plan_yaml(raw, "travel_planning").unwrap();
        assert_eq!(p.topic, "travel_planning");
        assert_eq!(p.files.len(), 4);
        assert_eq!(p.files[0].path, "TLDR.md");
        assert!(p.files[3].path.contains("memory/"));
    }

    #[test]
    fn parse_plan_yaml_tolerates_chatter_and_fences() {
        let raw = "Sure, here's the plan:\n\
                   ```yaml\n\
                   topic: scratch\n\
                   files:\n  - path: TLDR.md\n    description: x\n\
                   ```\n\
                   Hope that helps!";
        let p = parse_plan_yaml(raw, "scratch").unwrap();
        assert_eq!(p.topic, "scratch");
        assert_eq!(p.files.len(), 1);
    }

    #[test]
    fn parse_plan_yaml_rejects_topic_mismatch() {
        let raw = "topic: wrong\nfiles:\n  - path: TLDR.md\n    description: x\n";
        let err = parse_plan_yaml(raw, "expected").unwrap_err();
        assert!(matches!(err, PromoteError::ParseFailed(_)));
    }

    #[test]
    fn parse_plan_yaml_rejects_empty_files() {
        let raw = "topic: scratch\nfiles: []\n";
        let err = parse_plan_yaml(raw, "scratch").unwrap_err();
        assert!(matches!(err, PromoteError::ParseFailed(_)));
    }

    #[test]
    fn parse_plan_yaml_no_topic_marker_errors() {
        let raw = "this is not yaml at all";
        let err = parse_plan_yaml(raw, "anything").unwrap_err();
        assert!(matches!(err, PromoteError::ParseFailed(_)));
    }

    #[test]
    fn parse_file_blocks_round_trip() {
        let raw = "\
<<<FILE: TLDR.md >>>
家族財務助理

<<<FILE: SUMMARY.md >>>
管理 Owner 家庭收支、預算追蹤。

<<<FILE: memory/notes.md >>>
歷史對話。
";
        let blocks = parse_file_blocks(raw).unwrap();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].0, "TLDR.md");
        assert_eq!(blocks[0].1, "家族財務助理");
        assert_eq!(blocks[1].0, "SUMMARY.md");
        assert!(blocks[1].1.contains("管理 Owner"));
        assert_eq!(blocks[2].0, "memory/notes.md");
    }

    #[test]
    fn parse_file_blocks_handles_marker_inside_content() {
        // Only lines that BEGIN with the marker should be treated as
        // separators; a marker mid-line inside content should be left alone.
        let raw = "\
<<<FILE: TLDR.md >>>
this line mentions <<<FILE: ignore >>> as text
real content
";
        let blocks = parse_file_blocks(raw).unwrap();
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].1.contains("real content"));
    }

    #[test]
    fn write_then_read_plan_round_trip() {
        let dir = TempDir::new().unwrap();
        let topic_dir = dir.path().join(TOPICS_DIR).join("scratch");
        fs::create_dir_all(&topic_dir).unwrap();

        let plan = PlanProposal {
            topic: "scratch".into(),
            files: vec![
                PlanFile {
                    path: "TLDR.md".into(),
                    description: "one line".into(),
                },
                PlanFile {
                    path: "memory/log.md".into(),
                    description: "history".into(),
                },
            ],
        };

        write_plan(dir.path(), "scratch", &plan).unwrap();
        let loaded = read_plan(dir.path(), "scratch").unwrap();
        assert_eq!(loaded, plan);

        let plan_path = topic_dir.join(PLAN_FILE);
        assert!(plan_path.is_file());
    }

    #[test]
    fn read_plan_missing_returns_err() {
        let dir = TempDir::new().unwrap();
        let err = read_plan(dir.path(), "doesnt-exist").unwrap_err();
        assert!(matches!(err, PromoteError::PlanMissing(_)));
    }

    #[test]
    fn build_planning_prompt_includes_topic_name() {
        let p = build_planning_prompt("專案代號");
        assert!(p.contains("\"專案代號\""));
        assert!(p.contains("topic: 專案代號"));
    }

    #[test]
    fn build_execute_prompt_lists_plan_files() {
        let plan = PlanProposal {
            topic: "scratch".into(),
            files: vec![
                PlanFile {
                    path: "TLDR.md".into(),
                    description: "one line".into(),
                },
                PlanFile {
                    path: "SUMMARY.md".into(),
                    description: "summary".into(),
                },
            ],
        };
        let p = build_execute_prompt(&plan);
        assert!(p.contains("scratch"));
        assert!(p.contains("- TLDR.md: one line"));
        assert!(p.contains("- SUMMARY.md: summary"));
        assert!(p.contains(FILE_MARKER));
    }
}
