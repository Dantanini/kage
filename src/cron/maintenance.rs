
use std::io::{self, Write};
use std::path::Path;
use std::path::PathBuf;

use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use teloxide::types::ChatId;
use tokio::process::Command;
use tracing::{info, warn};

use crate::agents::LoadedAgent;
use crate::audit::writer::{AuditEvent, AuditSink};
use crate::audit::EventType;
use crate::bot::dispatcher::AgentDispatcher;
use crate::bot::effort::EffortLevel;
use crate::bot::tg_sender::{split_numbered, SendTarget, TgSender, MAX_CHARS_PER_MSG};
use crate::kokoro::repo_files;

use super::{credential_check, taipei_offset, tidy_metrics, unpushed};

/// Declarative maintenance config, embedded in a [`CronJob`](super::CronJob).
/// Presence of this block flags the job as a maintenance job — the scheduler
/// then ignores `agent` / `prompt` / `notify_only`. Every field carries a
/// serde default so a legacy schedule.yaml (no maintenance block) still parses
/// and a minimal `maintenance: {}` gets the full default behaviour.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MaintenanceSpec {
    /// Which agents to maintain. Empty = every agent in `config.yaml`.
    #[serde(default)]
    pub agents: Vec<String>,
    /// Run `git fetch` + ff-only pull for each repo that is a git repo.
    #[serde(default = "default_true")]
    pub git_sync: bool,
    /// Rotate `memory/conversation-log.jsonl` once it exceeds this many KB.
    /// `0` disables rotation entirely.
    #[serde(default = "default_log_rotate_kb")]
    pub log_rotate_kb: u64,
    /// On rotation, how many tail lines stay in the live log. Protects the
    /// next day's L0 "most-recent-N-turns" from being archived away.
    #[serde(default = "default_log_keep_tail_lines")]
    pub log_keep_tail_lines: usize,
    /// Agent whose repo receives the mirror of the assistant's memory
    /// directory, under `ai-auto-memory/`. Empty disables the mirror.
    ///
    /// Absent means "the instance's main agent" (see
    /// [`MaintenanceSpec::mirror_target`]), so moving the main agent does not
    /// silently stop the sync. An explicit name is used as written; an empty
    /// string disables the mirror. An unknown name is reported, not guessed at.
    #[serde(default)]
    pub memory_mirror_agent: Option<String>,
    /// Wake the agent for a maintenance turn when its working tree is dirty.
    #[serde(default = "default_true")]
    pub wake_agent: bool,
    /// Effort tier (1..=5) for the maintenance turn.
    #[serde(default = "default_effort")]
    pub effort: u8,
    #[serde(default)]
    pub reset_sessions: bool,
    /// Clean only verified idle Cargo debug caches after memory maintenance.
    /// Disable explicitly with `disk_cleanup: false`; uncertain data is kept.
    #[serde(default = "default_true")]
    pub disk_cleanup: bool,
    /// Warn at the top of the nightly report when free space on the data
    /// directory's filesystem drops below this many GiB. Absent means
    /// min(30 GiB, 10% of the filesystem) so a small disk does not warn every
    /// night; 0 disables the warning.
    #[serde(default)]
    pub disk_warn_free_gib: Option<u64>,
    /// When the nightly report is posted. `on_problem` keeps quiet nights out
    /// of the chat (they are still recorded in the audit log).
    #[serde(default)]
    pub report: ReportMode,
    /// Have a model read the day's new messages and mark the ones that look
    /// like they carry a password or key no fixed shape matches. Mark-only:
    /// the report gets a line, nothing is held back. Off unless asked for —
    /// it spends model calls, and needs a vendor with a tool-free call.
    #[serde(default)]
    pub credential_check: bool,
}

/// When the nightly maintenance report is posted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportMode {
    /// Every night (default; unchanged behaviour).
    #[default]
    Always,
    /// Only when the run hit a problem; quiet nights are recorded in the audit log only.
    OnProblem,
}

/// Problems found by one nightly run; any of them makes the report worth sending.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NightlySignals {
    /// Any agent step reported a problem.
    pub agent_problem: bool,
    /// The memory mirror left files needing review.
    pub mirror_problem: bool,
    /// The disk cleanup returned an error, or left entries it set out to
    /// remove (deletion failed, or they changed after the final check).
    pub cleanup_failed: bool,
    /// Claude reports a logged-out status or the hard login deadline has passed.
    pub logged_out: bool,
    /// The Claude login expires within the warning window.
    pub login_expiring: bool,
    /// Free space is below the warning threshold.
    pub low_space: bool,
    /// Free space could not be read.
    pub space_unreadable: bool,
}

impl NightlySignals {
    /// True when at least one problem was found.
    pub fn any(&self) -> bool {
        self.agent_problem
            || self.mirror_problem
            || self.cleanup_failed
            || self.logged_out
            || self.login_expiring
            || self.low_space
            || self.space_unreadable
    }
}

/// Whether the nightly report should be posted for this run.
pub fn should_send_report(mode: ReportMode, signals: &NightlySignals) -> bool {
    match mode {
        ReportMode::Always => true,
        ReportMode::OnProblem => signals.any(),
    }
}

fn default_true() -> bool {
    true
}
fn default_log_rotate_kb() -> u64 {
    200
}
fn default_log_keep_tail_lines() -> usize {
    50
}
fn default_effort() -> u8 {
    3
}

impl MaintenanceSpec {
    /// Name of the agent whose repo receives the memory mirror: the explicit
    /// `memory_mirror_agent` when configured, otherwise `main_agent`. `None`
    /// means the mirror is off (explicitly empty, or no main agent known).
    pub fn mirror_target<'a>(&'a self, main_agent: Option<&'a str>) -> Option<&'a str> {
        let name = match self.memory_mirror_agent.as_deref() {
            Some(explicit) => explicit,
            None => main_agent?,
        };
        if name.is_empty() {
            None
        } else {
            Some(name)
        }
    }
}

impl Default for MaintenanceSpec {
    fn default() -> Self {
        Self {
            agents: Vec::new(),
            git_sync: default_true(),
            log_rotate_kb: default_log_rotate_kb(),
            log_keep_tail_lines: default_log_keep_tail_lines(),
            memory_mirror_agent: None,
            wake_agent: default_true(),
            reset_sessions: false,
            disk_cleanup: true,
            disk_warn_free_gib: None,
            report: ReportMode::Always,
            credential_check: false,
            effort: default_effort(),
        }
    }
}

impl MaintenanceSpec {
    /// Resolve [`Self::effort`] into an [`EffortLevel`], clamping an
    /// out-of-range value to the default rather than dropping the whole job.
    pub fn effort_level(&self) -> EffortLevel {
        EffortLevel::from_u8(self.effort).unwrap_or_default()
    }
}

// --- log rotation --------------------------------------------------------

/// What a successful [`rotate_conversation_log`] moved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotateOutcome {
    /// Lines appended to the monthly archive.
    pub archived_lines: usize,
    /// Lines kept in the (now-slim) live log.
    pub kept_lines: usize,
    /// Absolute path of the archive file written.
    pub archive_path: PathBuf,
}

/// Rotate `log_path` when it exceeds `threshold_bytes`: the last
/// `keep_tail_lines` lines stay in the live file, everything before is appended
/// to `<parent>/archive/conversation-log-<archive_month>.jsonl` (created on
/// demand). The live file is replaced atomically (temp file + rename) so a
/// crash mid-rotation never truncates it.
///
/// Returns `Ok(None)` — nothing to do — when rotation is disabled
/// (`threshold_bytes == 0`), the file is missing, it is already under the
/// threshold, or it has `<= keep_tail_lines` lines (nothing archivable without
/// dropping the tail we must keep). Line count is conserved:
/// `archived_lines + kept_lines == total lines before rotation`.
pub fn rotate_conversation_log(
    log_path: &Path,
    threshold_bytes: u64,
    keep_tail_lines: usize,
    archive_month: &str,
) -> io::Result<Option<RotateOutcome>> {
    if threshold_bytes == 0 {
        return Ok(None); // rotation disabled
    }
    let meta = match std::fs::metadata(log_path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if meta.len() <= threshold_bytes {
        return Ok(None);
    }

    let content = std::fs::read_to_string(log_path)?;
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len();
    if total <= keep_tail_lines {
        // Can't archive anything without eating into the tail we must keep.
        return Ok(None);
    }
    let split = total - keep_tail_lines;
    let (archive_lines, keep_lines) = lines.split_at(split);

    let parent = log_path.parent().unwrap_or_else(|| Path::new("."));
    let archive_dir = parent.join("archive");
    std::fs::create_dir_all(&archive_dir)?;
    let archive_path = archive_dir.join(format!("conversation-log-{archive_month}.jsonl"));

    // Append the archived slice to the monthly archive (additive; safe).
    {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&archive_path)?;
        for line in archive_lines {
            f.write_all(line.as_bytes())?;
            f.write_all(b"\n")?;
        }
        f.sync_data()?;
    }

    // Atomically rewrite the live log with only the kept tail.
    let mut tmp_name = log_path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "conversation-log.jsonl".into());
    tmp_name.push(".rotate.tmp");
    let tmp_path = parent.join(tmp_name);
    {
        let mut kept = String::new();
        for line in keep_lines {
            kept.push_str(line);
            kept.push('\n');
        }
        std::fs::write(&tmp_path, kept)?;
    }
    std::fs::rename(&tmp_path, log_path)?;

    Ok(Some(RotateOutcome {
        archived_lines: archive_lines.len(),
        kept_lines: keep_lines.len(),
        archive_path,
    }))
}

// --- pending-distill marker ------------------------------------------------

/// One rotation whose archived lines have NOT yet been sedimented by a
/// successful maintenance turn. Persisted so that a failed / skipped wake on
/// rotation night does not lose the catch-up instruction: the note rides on
/// every subsequent night's prompt until a wake succeeds and clears the file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingDistill {
    /// Archive file the rotated lines were appended to.
    pub archive_path: PathBuf,
    /// How many lines that rotation moved.
    pub archived_lines: usize,
    /// When the rotation happened (Taipei time, RFC3339).
    pub rotated_at: String,
}

/// Marker file location: kage-managed bookkeeping, kept inside the agent's
/// archive dir so it is self-contained per repo. The maintenance turn does not
/// manage it — kage appends on rotation and clears after a successful wake.
fn pending_distill_path(repo: &Path) -> PathBuf {
    repo_files::PENDING_DISTILL.path(repo)
}

/// Append tonight's rotation to the pending-distill marker (creating it on
/// demand). Returns the full pending list after the append.
pub fn append_pending_distill(repo: &Path, o: &RotateOutcome, rotated_at: &str) -> io::Result<Vec<PendingDistill>> {
    let mut list = load_pending_distill(repo);
    list.push(PendingDistill {
        archive_path: o.archive_path.clone(),
        archived_lines: o.archived_lines,
        rotated_at: rotated_at.to_string(),
    });
    let path = pending_distill_path(repo);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(&list)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    std::fs::write(&path, json)?;
    Ok(list)
}

/// Load the pending-distill list. Missing file = empty (the common case).
/// A corrupt file is logged and treated as empty rather than blocking the
/// whole maintenance run — the raw archive files are the durable record.
pub fn load_pending_distill(repo: &Path) -> Vec<PendingDistill> {
    let path = pending_distill_path(repo);
    match std::fs::read_to_string(&path) {
        Ok(s) => serde_json::from_str(&s).unwrap_or_else(|e| {
            warn!(
                target: "kage::cron",
                path = %path.display(),
                "pending-distill marker unparsable — treating as empty: {e}"
            );
            Vec::new()
        }),
        Err(_) => Vec::new(),
    }
}

/// Clear the marker after a successful maintenance turn. Missing file is fine.
pub fn clear_pending_distill(repo: &Path) -> io::Result<()> {
    match std::fs::remove_file(pending_distill_path(repo)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

// --- files kage writes into the repo -------------------------------------
//
// The single list lives in `crate::kokoro::repo_files`. Here: keep its
// scratch files out of version control, commit its records, and — after the
// agent's nightly turn — commit whatever the agent left behind.

/// One line of `git status --porcelain -z`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirtyPath {
    /// The two status letters (`" M"`, `"??"`, `"R "` …).
    pub code: String,
    /// Repo-relative path (the new one for a rename).
    pub path: String,
    /// The old path of a rename or copy.
    pub orig: Option<String>,
}

/// Parse `git status --porcelain -z` output. `-z` because the plain form
/// quotes and escapes non-ASCII names, and every agent here names files in
/// Chinese.
pub fn parse_porcelain_z(raw: &str) -> Vec<DirtyPath> {
    let mut out = Vec::new();
    let mut fields = raw.split('\0');
    while let Some(rec) = fields.next() {
        if rec.len() < 4 || !rec.is_char_boundary(3) {
            continue;
        }
        let code = rec[..2].to_string();
        let orig = if code.contains('R') || code.contains('C') {
            fields.next().map(str::to_string)
        } else {
            None
        };
        out.push(DirtyPath { code, path: rec[3..].to_string(), orig });
    }
    out
}

/// Every uncommitted path, untracked files listed one by one (not as their
/// folder) so each can be weighed on its own.
async fn dirty_paths(repo: &Path) -> Result<Vec<DirtyPath>, String> {
    run_git(repo, &["status", "--porcelain", "-z", "--untracked-files=all"])
        .await
        .map(|raw| parse_porcelain_z(&raw))
}

/// Pathspecs for `--pathspec-from-file`, NUL-separated, each taken literally.
fn pathspec_input<'a>(paths: impl Iterator<Item = &'a str>) -> Vec<u8> {
    let mut out = Vec::new();
    for p in paths {
        out.extend_from_slice(b":(literal)");
        out.extend_from_slice(p.as_bytes());
        out.push(0);
    }
    out
}

/// What `git add` is given: paths still in the work tree, or deleted from it
/// but still in the index (` D`). A staged deletion or the old side of a
/// staged rename is already in the index the way it will be committed, and
/// naming it to `git add` fails the whole call.
fn paths_to_add<'a>(repo: &Path, paths: &[&'a DirtyPath]) -> Vec<&'a str> {
    paths
        .iter()
        .filter(|d| repo.join(&d.path).symlink_metadata().is_ok() || d.code.as_bytes().get(1) == Some(&b'D'))
        .map(|d| d.path.as_str())
        .collect()
}

/// What `git commit` is given: every path, plus the old side of a rename. A
/// copy's source is not part of the change.
fn paths_to_commit<'a>(paths: &[&'a DirtyPath]) -> Vec<&'a str> {
    let mut out = Vec::new();
    for d in paths {
        out.push(d.path.as_str());
        if d.code.contains('R') {
            if let Some(o) = &d.orig {
                out.push(o.as_str());
            }
        }
    }
    out
}

/// Stage and commit exactly `paths` (additions, changes, deletions, renames),
/// leaving whatever else is staged alone.
async fn commit_paths(repo: &Path, paths: &[&DirtyPath], subject: &str, body: &str) -> Result<(), String> {
    let add = paths_to_add(repo, paths);
    if !add.is_empty() {
        run_git_stdin(
            repo,
            &["add", "-A", "--pathspec-from-file=-", "--pathspec-file-nul"],
            &pathspec_input(add.into_iter()),
        )
        .await?;
    }
    let msg = format!("{subject}\n\n{body}");
    run_git_stdin(
        repo,
        &["commit", "-q", "-m", &msg, "--pathspec-from-file=-", "--pathspec-file-nul"],
        &pathspec_input(paths_to_commit(paths).into_iter()),
    )
    .await
    .map(|_| ())
}

/// Commit kage's own records so they never count as "the agent has new
/// material to sediment".
///
/// Best-effort throughout: a repo mid-rebase or a commit that fails for any
/// reason must not stop the nightly run. The worst case is one redundant
/// wake, which is where we were already.
///
/// Returns git's error when listing, staging or the commit itself was
/// refused, so the caller can put it in the report: a log that silently
/// stops reaching version control is the history this commit exists to keep.
async fn commit_own_log(repo: &std::path::Path) -> Option<String> {
    let dirty = match dirty_paths(repo).await {
        Ok(d) => d,
        Err(e) => return Some(e),
    };
    // Only kage's records, and only the ones with something to commit; the
    // agent's own changes (staged or not) stay as they are and still count
    // as new material below.
    //
    // A record folder or pattern can also catch something the agent put
    // there; one that looks like a credential, or is a folder, is left for
    // the leftover checks after the agent's turn.
    let tangled = entangled(&dirty);
    let own: Vec<&DirtyPath> = dirty
        .iter()
        .filter(|d| {
            repo_files::is_record(&d.path)
                && !tangled.contains(d.path.as_str())
                && d.orig.as_deref().is_none_or(repo_files::is_record)
                && !secret_name(&d.path)
                && !partly_staged(&d.code)
                && !d.path.ends_with('/')
                && !repo.join(&d.path).symlink_metadata().is_ok_and(|m| m.is_dir())
                && !holds_a_secret_by_pattern(repo, d)
        })
        .collect();
    if own.is_empty() {
        return None;
    }
    match commit_paths(
        repo,
        &own,
        "chore(kage): 保存對話流水帳",
        "由 kage 自動提交。這是記憶的第四層（最完整的原始對話），\n\
         留著是為了日後反追蹤細節。",
    )
    .await
    {
        Ok(()) => {
            info!(target: "kage::cron", repo = %repo.display(), files = own.len(), "committed kage-owned records");
            None
        }
        Err(e) => {
            warn!(
                target: "kage::cron",
                repo = %repo.display(),
                error = %e,
                "could not commit kage-owned records — agent may be woken redundantly"
            );
            Some(e)
        }
    }
}

/// A record that only matches by pattern (a stage brief, a rotated log) can
/// also be something an agent wrote — an ordinary job named `review-stage1`
/// reports to a file that looks the same. Its content is read before kage
/// commits it for itself; the fixed records (the log, the summary) are kage's
/// own and are not, as the log can quote anything a person pasted.
///
/// A file larger than the per-file limit is held back unread.
fn holds_a_secret_by_pattern(repo: &Path, d: &DirtyPath) -> bool {
    if !repo_files::is_pattern_record(&d.path) {
        return false;
    }
    // The monthly archives of the conversation log are the log's own lines
    // moved: the log is committed without a scan, so its archive is too.
    // Only the name rotation itself produces (`conversation-log-YYYY-MM.jsonl`)
    // counts: anything else under the same folder is read like any record.
    if repo_files::is_rotated_log_archive(&d.path) {
        return false;
    }
    let path = repo.join(&d.path);
    // Only a plain file is opened: a link to a pipe would block the open for
    // as long as nobody writes to it, with the agent's turn lock held.
    let meta = match path.symlink_metadata() {
        Ok(m) => m,
        // Deleted: there is no content to hold back (a removal of a tracked
        // record is committed like any other change).
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    if !meta.is_file() {
        return true;
    }
    // Read whole, so a pattern split by any amount of whitespace is seen; the
    // size is capped first (the leftover checks decline a larger file anyway).
    if meta.len() > LEFTOVER_FILE_MAX_BYTES {
        return true;
    }
    match std::fs::read(&path) {
        Ok(content) => secret_content(&content),
        // Cannot be read through: not committed on a guess.
        Err(_) => true,
    }
}

/// List kage's scratch files in the repo's local exclude file, so git never
/// shows them as untracked. Only that file is written: no commit, no index
/// change — safe while the agent's own turn is working in the repo.
async fn exclude_scratch(repo: &Path) -> Result<(), String> {
    let abs = |p: String| {
        let p = PathBuf::from(p.trim());
        if p.is_absolute() { p } else { repo.join(p) }
    };
    // A linked work tree reads `info/exclude` from the common directory.
    let common_dir = abs(run_git(repo, &["rev-parse", "--git-common-dir"]).await?);

    let exclude = common_dir.join("info").join("exclude");
    let current = std::fs::read_to_string(&exclude).unwrap_or_default();
    let missing: Vec<String> = repo_files::exclude_lines()
        .into_iter()
        .filter(|l| !current.lines().any(|c| c.trim() == l))
        .collect();
    if !missing.is_empty() {
        let mut add = String::new();
        if !current.is_empty() && !current.ends_with('\n') {
            add.push('\n');
        }
        add.push_str("# kage: its own scratch files (see src/kokoro/repo_files.rs)\n");
        for l in &missing {
            add.push_str(l);
            add.push('\n');
        }
        std::fs::create_dir_all(common_dir.join("info"))
            .and_then(|()| std::fs::OpenOptions::new().create(true).append(true).open(&exclude))
            .and_then(|mut f| f.write_all(add.as_bytes()))
            .map_err(|e| format!("寫不進 {}：{e}", exclude.display()))?;
    }
    Ok(())
}

/// Keep kage's scratch files out of version control: list them in the repo's
/// local exclude file, and untrack any an earlier commit picked up (an agent
/// running `git add -A` used to do exactly that, and the file then showed as
/// changed or deleted every night).
///
/// The untracking commit is built on a throwaway index so it records only
/// those removals: the work-tree copy stays (a notice still waiting to be
/// read is still read), and whatever the agent has staged stays staged.
///
/// Returns the paths it untracked.
async fn keep_scratch_out_of_git(repo: &Path) -> Result<Vec<String>, String> {
    let abs = |p: String| {
        let p = PathBuf::from(p.trim());
        if p.is_absolute() { p } else { repo.join(p) }
    };
    let git_dir = abs(run_git(repo, &["rev-parse", "--git-dir"]).await?);
    exclude_scratch(repo).await?;

    let scratch = repo_files::scratch_paths();
    let split = |raw: String| -> Vec<String> {
        raw.split('\0').filter(|p| !p.is_empty()).map(str::to_string).collect()
    };
    // The commit everything below is based on, read once: the tree, the
    // parent and the compare-and-swap all use this value, so a commit that
    // lands meanwhile makes the swap fail instead of being undone.
    let old = run_git(repo, &["rev-parse", "--verify", "-q", "HEAD"]).await.ok().map(|h| h.trim().to_string());
    let tracked: Vec<String> = match &old {
        Some(head) => {
            let mut ls: Vec<&str> = vec!["ls-tree", "-r", "-z", "--name-only", head.as_str(), "--"];
            ls.extend(scratch.iter().copied());
            split(run_git(repo, &ls).await?)
        }
        // A repo without commits has nothing tracked; the index may still
        // hold a staged one (below).
        None => Vec::new(),
    };
    let mut ls_index: Vec<&str> = vec!["ls-files", "-z", "--"];
    ls_index.extend(scratch.iter().copied());
    let staged = split(run_git(repo, &ls_index).await?);
    if tracked.is_empty() && staged.is_empty() {
        return Ok(Vec::new());
    }
    for busy in ["MERGE_HEAD", "rebase-merge", "rebase-apply", "CHERRY_PICK_HEAD"] {
        if git_dir.join(busy).exists() {
            return Err(format!("倉正在合併或 rebase（{busy}），kage 的暫存檔下次再收"));
        }
    }
    if tracked.is_empty() {
        // Only staged, never committed: unstage, nothing to record.
        let mut drop: Vec<&str> = vec!["rm", "--cached", "-q", "-f", "--ignore-unmatch", "--"];
        drop.extend(staged.iter().map(String::as_str));
        run_git(repo, &drop).await?;
        return Ok(staged);
    }
    let old = old.unwrap_or_default();

    let tmp = std::env::temp_dir().join(format!(
        "kage-scratch-index-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    let result = async {
        let env = [("GIT_INDEX_FILE", tmp.as_os_str())];
        run_git_env(repo, &["read-tree", old.as_str()], &env).await?;
        let mut rm: Vec<&str> = vec!["rm", "--cached", "-q", "--"];
        rm.extend(tracked.iter().map(String::as_str));
        run_git_env(repo, &rm, &env).await?;
        let tree = run_git_env(repo, &["write-tree"], &env).await?;
        let new = run_git(
            repo,
            &[
                "commit-tree",
                tree.trim(),
                "-p",
                old.as_str(),
                "-m",
                "chore(kage): 不追蹤 kage 的暫存檔\n\n\
                 這些檔由 kage 寫入、讀完就清掉，不需要版本紀錄；已列進 .git/info/exclude。\n\
                 檔案本身留在工作區。",
            ],
        )
        .await?;
        // The real index lets go first, HEAD moves after. The other way round,
        // an index that could not be updated (another git holds its lock)
        // would be left with the old queue staged as an addition against the
        // new HEAD, and the agent's next commit would put it back. As it is,
        // a failure here leaves HEAD alone and the next night does it again;
        // a swap that fails after it leaves only staged removals of files
        // that are scratch anyway.
        let mut entries: Vec<&str> = vec!["ls-files", "-s", "-z", "--"];
        entries.extend(tracked.iter().chain(&staged).map(String::as_str));
        let saved = run_git(repo, &entries).await?;
        let mut drop: Vec<&str> = vec!["rm", "--cached", "-q", "-f", "--ignore-unmatch", "--"];
        drop.extend(tracked.iter().chain(&staged).map(String::as_str));
        run_git(repo, &drop).await?;
        // Compare-and-swap: refuses if HEAD moved meanwhile.
        if let Err(e) = run_git(repo, &["update-ref", "-m", "kage: untrack scratch files", "HEAD", new.trim(), old.as_str()]).await {
            // HEAD stays where it was, so the index goes back to what it
            // held: a version only staged there is not left unreferenced.
            return Err(match restore_index(repo, &saved).await {
                Ok(()) => e,
                Err(r) => format!("{e}；索引也沒能還原（{r}），暫存的內容已留在 refs/kage/rescued-index/ 底下"),
            });
        }
        Ok::<(), String>(())
    }
    .await;
    let _ = std::fs::remove_file(&tmp);
    result.map(|()| {
        let mut all = tracked;
        all.extend(staged.into_iter().filter(|p| !all.contains(p)).collect::<Vec<_>>());
        all
    })
}

/// Puts index entries (`git ls-files -s -z` output) back. When that fails too
/// — another git holds the index lock — each blob they named gets a ref, so
/// a version that only the index held is not left for the next cleanup.
async fn restore_index(repo: &Path, saved: &str) -> Result<(), String> {
    let put_back = run_git_stdin(repo, &["update-index", "-z", "--index-info"], saved.as_bytes()).await;
    if put_back.is_err() {
        for entry in saved.split('\0').filter(|e| !e.is_empty()) {
            let sha = entry.split_whitespace().nth(1).unwrap_or_default();
            if !sha.is_empty() {
                let name = format!("refs/kage/rescued-index/{sha}");
                let _ = run_git(repo, &["update-ref", name.as_str(), sha]).await;
            }
        }
    }
    put_back.map(|_| ())
}

/// Largest single file kage commits for an agent after its nightly turn.
pub const LEFTOVER_FILE_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Most files kage commits for an agent in one night.
pub const LEFTOVER_NIGHT_MAX_FILES: usize = 300;
/// Most bytes kage commits for an agent in one night.
pub const LEFTOVER_NIGHT_MAX_BYTES: u64 = 20 * 1024 * 1024;

/// Why a leftover file was not committed for the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Declined {
    /// Name or content looks like a key, token or `.env`.
    LooksSecret,
    /// Larger than [`LEFTOVER_FILE_MAX_BYTES`].
    TooBig,
    /// Tonight's leftovers together exceed the per-night limits.
    TooMany,
    /// An untracked folder git did not list file by file — another git
    /// repository inside this one — or a submodule. Committing it would add
    /// or move a bare pointer, not the files.
    Folder,
    /// Staged and work-tree versions differ: committing the work tree would
    /// throw away what the agent staged.
    StagedDiffers,
    /// The name is not valid UTF-8, so it cannot be handed back to git intact.
    BadName,
    /// git refused the commit.
    CommitFailed(String),
}

impl Declined {
    fn label(&self) -> String {
        match self {
            Self::LooksSecret => "像金鑰或 .env".into(),
            Self::TooBig => format!("單檔超過 {} MB", LEFTOVER_FILE_MAX_BYTES / (1024 * 1024)),
            Self::TooMany => format!(
                "一晚超過 {} 個或 {} MB",
                LEFTOVER_NIGHT_MAX_FILES,
                LEFTOVER_NIGHT_MAX_BYTES / (1024 * 1024)
            ),
            Self::Folder => "是資料夾（裡面可能是另一個 git 倉）".into(),
            Self::StagedDiffers => "暫存的版本和工作區不同，代提交會蓋掉暫存".into(),
            Self::BadName => "檔名不是 UTF-8".into(),
            Self::CommitFailed(e) => format!("提交失敗：{}", truncate(e, 120)),
        }
    }
}

/// Whether a file's name or opening bytes look like a credential.
pub fn looks_secret(rel: &str, content: &[u8]) -> bool {
    secret_name(rel) || secret_content(content)
}

/// The file name alone looks like a key, token or `.env`.
fn secret_name(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel).to_lowercase();
    name == ".env"
        || name.starts_with(".env.")
        || name.ends_with(".env")
        || [".pem", ".key", ".p12", ".pfx", ".jks", ".keystore", ".ppk"]
            .iter()
            .any(|ext| name.ends_with(ext))
        || ["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"].iter().any(|k| name.starts_with(k))
        || [".netrc", ".npmrc", ".pypirc", ".git-credentials"].contains(&name.as_str())
        || ["secret", "credential", "token", "password", "passwd", "oauth"]
            .iter()
            .any(|w| name.contains(w))
}

/// What `\b` stands for in the key patterns: the end of the text, anything but
/// an ASCII letter or digit, or a line break as JSON writes it. The regex `\b`
/// counts Chinese characters and `_` as part of the word, and misses a key
/// written right next to one.
const KEY_EDGE: &str = r"(?:^|$|[^0-9A-Za-z]|\\[nrt])";

/// The content carries a private key or a well-known token shape.
pub(super) fn secret_content(content: &[u8]) -> bool {
    let text = String::from_utf8_lossy(content);
    static PATTERNS: std::sync::OnceLock<Vec<regex::Regex>> = std::sync::OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        [
            r"-----BEGIN [A-Z ]*PRIVATE KEY-----",
            r#""private_key"\s*:"#,
            r"\bAKIA[0-9A-Z]{16}\b",
            r"\bgh[pousr]_[A-Za-z0-9]{30,}",
            r"\bgithub_pat_[A-Za-z0-9_]{30,}",
            r"\bxox[abprs]-[A-Za-z0-9-]{10,}",
            r"\bsk-[A-Za-z0-9_-]{20,}",
            r"\bAIza[0-9A-Za-z_-]{35}\b",
            r"\b[0-9]{8,10}:AA[A-Za-z0-9_-]{33}\b",
        ]
        .iter()
        .map(|p| regex::Regex::new(&p.replace(r"\b", KEY_EDGE)).expect("static pattern"))
        .collect()
    });
    patterns.iter().any(|re| re.is_match(&text))
}

/// Size and mtime, or "gone" for a deletion: enough to tell "the same file,
/// still stuck" from "changed since".
/// Staged and work-tree versions both differ (`MM`, `AM`, `RM` …).
fn partly_staged(code: &str) -> bool {
    let b = code.as_bytes();
    let (x, y) = (b.first().copied().unwrap_or(b' '), b.get(1).copied().unwrap_or(b' '));
    x != b' ' && x != b'?' && y != b' ' && y != b'?'
}

/// Prefix for a file declined only because the night's batch was too big:
/// stuck only while the batch still is.
const TOO_MANY_MARK: &str = "many|";

fn fingerprint(repo: &Path, d: &DirtyPath) -> String {
    // The status letters are part of it: staging a declined file changes it.
    // So is the old path of a rename: one declined because something was
    // written there is committable once that is gone, with nothing about the
    // renamed file itself having changed.
    match &d.orig {
        Some(orig) => format!("{}|{}|{}", d.code, file_fingerprint(repo, &d.path), file_fingerprint(repo, orig)),
        None => format!("{}|{}", d.code, file_fingerprint(repo, &d.path)),
    }
}

fn file_fingerprint(repo: &Path, rel: &str) -> String {
    match repo.join(rel).symlink_metadata() {
        Ok(m) => {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            format!("{}:{mtime}", m.len())
        }
        Err(_) => "gone".into(),
    }
}

/// Files kage declined to commit, by path, with their fingerprint when it
/// did. Lets the next nights tell an unchanged stuck file (reported once,
/// wakes nobody) from new material.
fn load_stuck(repo: &Path) -> std::collections::BTreeMap<String, String> {
    let path = repo_files::MAINTENANCE_STUCK.path(repo);
    if path.symlink_metadata().is_ok_and(|m| !m.is_file()) {
        return Default::default();
    }
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_stuck(repo: &Path, stuck: &std::collections::BTreeMap<String, String>) {
    let path = repo_files::MAINTENANCE_STUCK.path(repo);
    // Never write through a link someone put in its place.
    if path.symlink_metadata().is_ok_and(|m| !m.is_file()) {
        let _ = std::fs::remove_file(&path);
    }
    let res = if stuck.is_empty() {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    } else {
        path.parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&path, serde_json::to_string(stuck).unwrap_or_default()))
    };
    if let Err(e) = res {
        warn!(target: "kage::cron", repo = %repo.display(), "stuck-file marker write failed: {e}");
    }
}

/// What kage did with the files still uncommitted after the agent's turn.
#[derive(Debug, Default)]
pub struct Leftovers {
    /// Committed for the agent.
    pub committed: Vec<String>,
    /// Not committed, with why.
    pub declined: Vec<(String, Declined)>,
}

/// Paths named by more than one status entry — counting the old side of a
/// rename. Typical: a staged deletion (or rename away) and a new file
/// written at the same path. The work tree no longer says what the staging
/// meant, so neither entry is committed for the agent.
fn entangled(dirty: &[DirtyPath]) -> std::collections::HashSet<&str> {
    let mut seen = std::collections::HashSet::new();
    let mut twice = std::collections::HashSet::new();
    for d in dirty {
        for p in std::iter::once(d.path.as_str()).chain(d.orig.as_deref()) {
            if !seen.insert(p) {
                twice.insert(p);
            }
        }
    }
    twice
}

/// Size of a regular file (0 for anything else, or a deletion).
fn regular_file_len(repo: &Path, rel: &str) -> u64 {
    repo.join(rel).symlink_metadata().ok().filter(|m| m.is_file()).map_or(0, |m| m.len())
}

/// The checks that need no file content: why this one entry would not be
/// committed for the agent, if anything.
fn per_file_decline(repo: &Path, d: &DirtyPath, tangled: &std::collections::HashSet<&str>) -> Option<Declined> {
    let meta = repo.join(&d.path).symlink_metadata().ok();
    if d.path.contains('\u{FFFD}') || d.orig.as_deref().is_some_and(|o| o.contains('\u{FFFD}')) {
        Some(Declined::BadName)
    } else if d.path.ends_with('/') || meta.as_ref().is_some_and(|m| m.is_dir()) {
        Some(Declined::Folder)
    } else if partly_staged(&d.code)
        || tangled.contains(d.path.as_str())
        || d.orig.as_deref().is_some_and(|o| tangled.contains(o))
    {
        Some(Declined::StagedDiffers)
    } else if meta.as_ref().map_or(0, |m| m.len()) > LEFTOVER_FILE_MAX_BYTES {
        Some(Declined::TooBig)
    } else if secret_name(&d.path) || d.orig.as_deref().is_some_and(secret_name) {
        Some(Declined::LooksSecret)
    } else {
        None
    }
}

/// Most names a commit message lists, and most bytes the list takes: the
/// whole message is one argument, and Linux refuses one past 128 KiB.
const COMMIT_LIST_MAX_NAMES: usize = 100;
const COMMIT_LIST_MAX_BYTES: usize = 12_000;

/// The files of a batch for the commit message — the first ones, then how
/// many were left out. The commit itself has them all.
fn commit_list(paths: &[&DirtyPath]) -> String {
    let mut out = String::new();
    let mut shown = 0;
    for d in paths.iter().take(COMMIT_LIST_MAX_NAMES) {
        let line = format!("- {}\n", d.path);
        if out.len() + line.len() > COMMIT_LIST_MAX_BYTES {
            break;
        }
        out.push_str(&line);
        shown += 1;
    }
    if shown < paths.len() {
        out.push_str(&format!("（另 {} 個未列出）\n", paths.len() - shown));
    }
    out
}

/// Commit what the agent left uncommitted after its nightly turn, within the
/// limits; anything that looks like a credential, or is too big, stays out.
async fn commit_leftovers(repo: &Path, dirty: &[DirtyPath]) -> Leftovers {
    let mut out = Leftovers::default();
    // Cheap checks first (name, kind, size), then the night's limits, and only
    // then read content — a repo with thousands of leftovers is declined
    // without reading them.
    let mut take: Vec<(&DirtyPath, u64)> = Vec::new();
    let tangled = entangled(dirty);
    let mut listed = std::collections::HashSet::new();
    for d in dirty {
        if !listed.insert(d.path.as_str()) {
            continue;
        }
        match per_file_decline(repo, d, &tangled) {
            Some(w) => out.declined.push((d.path.clone(), w)),
            None => take.push((d, regular_file_len(repo, &d.path))),
        }
    }
    let bytes: u64 = take.iter().map(|(_, n)| n).sum();
    if take.len() > LEFTOVER_NIGHT_MAX_FILES || bytes > LEFTOVER_NIGHT_MAX_BYTES {
        out.declined.extend(take.iter().map(|(d, _)| (d.path.clone(), Declined::TooMany)));
        return out;
    }
    let mut ok: Vec<&DirtyPath> = Vec::new();
    for (d, size) in take {
        // The whole file (each is at most LEFTOVER_FILE_MAX_BYTES), not a prefix.
        if size > 0 && std::fs::read(repo.join(&d.path)).is_ok_and(|c| secret_content(&c)) {
            out.declined.push((d.path.clone(), Declined::LooksSecret));
        } else {
            ok.push(d);
        }
    }
    if ok.is_empty() {
        return out;
    }
    let list = commit_list(&ok);
    match commit_paths(
        repo,
        &ok,
        "chore(kage): 代提交夜間整理後仍未提交的檔",
        &format!("夜間記憶整理的回合結束後，這些檔仍未提交，由 kage 代為提交：\n{list}"),
    )
    .await
    {
        Ok(()) => out.committed = ok.iter().map(|d| d.path.clone()).collect(),
        Err(e) => out
            .declined
            .extend(ok.iter().map(|d| (d.path.clone(), Declined::CommitFailed(e.clone())))),
    }
    out
}

/// "a、b、c 等 12 個檔" — at most three names, then the count.
fn name_files(paths: &[String]) -> String {
    let shown: Vec<&str> = paths.iter().take(3).map(String::as_str).collect();
    if paths.len() > shown.len() {
        format!("{} 等 {} 個檔", shown.join("、"), paths.len())
    } else {
        shown.join("、")
    }
}

/// Per-folder counts for a long list ("memory/評測 23480、data/yt 911").
fn by_folder(paths: &[String]) -> String {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for p in paths {
        let folder = match p.match_indices('/').nth(1) {
            Some((i, _)) => p[..i].to_string(),
            None => p.rsplit_once('/').map_or_else(|| ".".to_string(), |(d, _)| d.to_string()),
        };
        match counts.iter_mut().find(|(f, _)| *f == folder) {
            Some((_, n)) => *n += 1,
            None => counts.push((folder, 1)),
        }
    }
    counts.sort_by(|a, b| b.1.cmp(&a.1));
    counts
        .iter()
        .take(4)
        .map(|(f, n)| format!("{f} {n}"))
        .collect::<Vec<_>>()
        .join("、")
}

// --- wake decision -------------------------------------------------------

/// When somebody last spoke to the agent, going by the live log: the time of
/// the newest row written for a person's message. The agent's own replies
/// and scheduled turns do not count. `None` = no such row, or no log.
pub fn newest_spoken_at(log_path: &Path) -> Option<DateTime<Utc>> {
    #[derive(Deserialize)]
    struct Row {
        ts: DateTime<Utc>,
        role: String,
    }
    let raw = std::fs::read(log_path).ok()?;
    raw.split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<Row>(line).ok())
        .filter(|row| row.role == "user")
        .map(|row| row.ts)
        .max()
}

/// How far back the first nightly run reaches when it starts an agent's
/// record: one nightly interval. Applied once — the record then holds a fixed
/// point in time, so the reach does not slide forward on later nights.
const FIRST_NIGHT_WINDOW: TimeDelta = TimeDelta::hours(24);

/// What kage keeps between nights about one agent's conversation and its
/// tidy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TidyRecord {
    /// Conversation up to here needs no tidy: a completed tidy covered it,
    /// or it was already older than [`FIRST_NIGHT_WINDOW`] when the record
    /// was started.
    pub tidied_through: DateTime<Utc>,
    /// The newest spoken row seen on a night whose tidy has not completed
    /// yet. Written as soon as the row is seen, so it outlives a failed or
    /// skipped turn, the row ageing, and the row being rotated out of the
    /// live log.
    #[serde(default)]
    pub owed: Option<DateTime<Utc>>,
}

impl TidyRecord {
    /// The record a first nightly run starts from.
    pub fn starting(now: DateTime<Utc>) -> Self {
        Self { tidied_through: now - FIRST_NIGHT_WINDOW, owed: None }
    }
}

/// The record of `repo`. Kept in the repo, among kage's scratch files (never
/// committed, never counted as a change), so it follows an agent that is
/// renamed or moved. `None` = none yet (or it cannot be read).
pub fn load_tidy_record(repo: &Path) -> Option<TidyRecord> {
    let path = repo_files::TIDY_RECORD.path(repo);
    // Only a plain file is read: never through a link put in its place.
    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return None;
    }
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// Write the record of `repo`.
pub fn save_tidy_record(repo: &Path, record: &TidyRecord) -> io::Result<()> {
    let path = repo_files::TIDY_RECORD.path(repo);
    // Never write through a link someone put in its place.
    if path.symlink_metadata().is_ok_and(|m| !m.is_file()) {
        std::fs::remove_file(&path)?;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string(record).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    std::fs::write(path, json)
}

/// The conversation still to be read back: what an earlier night already
/// owed, or what was said after the point the record says needs no tidy,
/// whichever is newer.
///
/// A tree the agent keeps clean by committing as it goes says nothing about
/// whether the day's conversation was ever read back and filed: on those
/// nights the status is empty and the agent used to be left asleep.
pub fn owed_talk(record: &TidyRecord, newest_spoken: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    let fresh = newest_spoken.filter(|at| *at > record.tidied_through);
    record.owed.max(fresh)
}

/// Bring the agent's record up to tonight — starting it on the first run —
/// and say what conversation is owed a tidy. Done before anything can go
/// wrong with the night: a turn that then fails, or a night skipped
/// altogether, leaves the record behind.
fn note_owed_talk(
    repo: &Path,
    newest_spoken: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> (TidyRecord, Option<DateTime<Utc>>) {
    let kept = load_tidy_record(repo);
    let record = kept.unwrap_or_else(|| TidyRecord::starting(now));
    let record = TidyRecord { owed: owed_talk(&record, newest_spoken), ..record };
    if kept != Some(record)
        && let Err(e) = save_tidy_record(repo, &record)
    {
        warn!(
            target: "kage::cron",
            repo = %repo.display(),
            "could not record the conversation owed a tidy (a failed turn tonight may not be made up for): {e}"
        );
    }
    (record, record.owed)
}

/// [`note_owed_talk`] for a nightly run: the record is one of kage's scratch
/// files, so it is listed as excluded first and nothing working in the repo
/// ever sees it as a new file. A folder that is not a repository has no git
/// to hide it from; that case is reported by the run itself.
async fn record_owed_talk(
    repo: &Path,
    newest_spoken: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> (TidyRecord, Option<DateTime<Utc>>) {
    if let Err(e) = exclude_scratch(repo).await {
        tracing::debug!(target: "kage::cron", repo = %repo.display(), "scratch files not listed as excluded: {e}");
    }
    note_owed_talk(repo, newest_spoken, now)
}

/// The part of the nightly prompt that says a conversation is still to be
/// read back, and how. Sent whenever one is owed — on its own when nothing is
/// uncommitted, after the list of files otherwise.
pub fn new_talk_note(newest_spoken: DateTime<Utc>) -> String {
    format!(
        "\n\n== 還沒整理的對話 ==\n\
         上次整理之後有新的對話（最新一則在 {}），還沒有人回頭整理過。\n\
         請重讀 memory/conversation-log.jsonl 裡上次整理之後的對話（上面若列了輪轉批次，較早的在那些封存檔裡），\
         逐件確認重要的事實、決定與約定都已經寫進記憶層；已經寫好的不用重寫，漏掉的補上並提交。\
         看完覺得都在、結構也夠用，就照實回報「對話沒有要補的」。",
        newest_spoken.with_timezone(&taipei_offset()).format("%m/%d %H:%M")
    )
}

/// Whether the agent should be woken for a maintenance turn, given the raw
/// `git status --porcelain` output. Non-empty (after trim) = dirty tree =
/// there is new material to sediment.
pub fn needs_wake(porcelain: &str) -> bool {
    !porcelain.trim().is_empty()
}

pub fn existing_skill_lines(repo: &std::path::Path) -> Vec<String> {
    crate::skills::SkillsRegistry::load_dir(&repo.join("skills"), "self")
        .unwrap_or_default()
        .into_iter()
        .map(|s| {
            format!(
                "{}{} — {}",
                s.name,
                if s.shared { "（共用，kage 放的）" } else { "" },
                s.description
            )
        })
        .collect()
}

pub fn build_maintenance_prompt(
    agent_name: &str,
    pending: &[PendingDistill],
    existing_skills: &[String],
) -> String {
    let pending: Vec<&PendingDistill> = pending.iter().filter(|p| p.archived_lines > 0).collect();
    let rotation_note = if pending.is_empty() {
        String::new()
    } else {
        let mut s = String::from(
            "\n注意：以下輪轉批次可能包含「尚未蒸餾」的對話——沉澱每日層之前，\
             請先讀這些檔案的尾端把未整理的部分補齊，再開始整理：",
        );
        for p in pending {
            s.push_str(&format!(
                "\n- {path}（{n} 行，輪轉於 {at}）",
                path = p.archive_path.display(),
                n = p.archived_lines,
                at = p.rotated_at
            ));
        }
        s
    };
    let mut out = format!(
        "[夜間記憶維護 — 背景排程，不在對話 thread 中執行]\n\
         你是「{agent}」agent。現在是每日深夜的系統維護時段，請對自己的記憶倉做一次整理：\n\
         1. 沉澱今天的每日層記錄，把重要的事實／決策上移到對應的長期層。\n\
         　 **先併再寫，重複的只留一份。** 今天動到的每個主題，先找記憶倉裡已經在講同一個主題的檔，\
         把新內容併進那個檔；找不到才開新檔，並在所在資料夾或上層的 INDEX.md 留一行指到它。\
         同一段內容在兩個地方都有時只留一份，另一處改成一行指路，寫出留下來的那個檔名。\n\
         2. 更新週彙整、月彙整（若有）。\n\
         3. 守記憶軟限：TLDR.md ≤ 4KB、SUMMARY.md ≤ 12KB；CONTEXT.md ≤ 16KB\
         （CONTEXT 超過的部分會被**靜默截斷**，尾巴根本進不了 prompt，比超標更糟）。\n\
         　 ⚠️ **這條現在會被程式量。** 你整理完之後 kage 會直接量檔案大小，\
         超標會出現在給 owner 的夜間報告裡。請將超出限制的檔案縮小至上限內，並確認檔案大小。\n\
         　 **超標時怎麼決定丟哪一個**（依序，先滿足前面的）：\n\
         　 (a) 已經寫進 memory/ 分類檔的，TLDR 只留一行指路，細節刪掉。\n\
         　 (b) 有更新版本的舊事實，直接刪，不要兩個版本並存。\n\
         　 (c) 三個月內沒有被用到、也沒有被引用過的具體事件。\n\
         　 (d) 仍然超標時，**保留規則、下沉事實**——見下一條。\n\
         4. **規則和事實要分開，而且規則優先留在最上層。**\n\
         　 「遇到 X 就要做 Y」「對這個人不能用 Z 的講法」這種是**規則**，\
         它的價值在於每一輪都必須被看到；而「他 8/24 吃了什麼」是**事實**，\
         需要時再查就好。**空間不夠時先犧牲事實。**\n\
         將影響判斷的規則放在每輪可見的位置。\n\
         5. **回頭清積壓**：memory/ 頂層若有 `notes-YYYY-MM-DD.md` 累積，\
         **今晚挑最舊的 3～5 個**歸位到對應的分類資料夾或長期層，然後刪掉原檔。\
         一次不要處理太多，寧可每晚穩定清幾個。\n\
         6. **順手看一下要不要一個 skill。**（你會看到這段，就代表今晚有東西要整理；\
         沒被喚醒的夜裡不做這件事。）\n\
         　 skill 是一份寫下來的作法，放在 `<你的 repo>/skills/<名字>/SKILL.md`，\
         kage 會在每一輪自動把它列進你的 context——**不必你自己記得去讀**。\n\
         　 什麼時候該寫一個：你發現自己**重複用同一套步驟做同一類任務**，\
         而那套步驟現在只存在於你的記憶檔裡、或每次都要重想。\n\
         　 什麼時候**不要**寫：已經有相似的（先看上面列出的既有 skill）、\
         只做過一兩次、或那件事本來就寫在記憶裡就夠了。**寧可不寫。**\n\
         　 格式：開頭 `---` frontmatter 兩個欄位 `name:`（要和資料夾同名）\
         和 `description:`（一句話，寫「什麼時候該用它」），然後是內文。\n\
         　 寫了就在回報裡講一句你加了什麼、為什麼。**不要一次寫很多個。**\n\
         7. **結構今晚就可以改，但只限「搬」與「併」。** 整理時發現分類不合用——\
         資料夾已經沒人用、同一個主題散在好幾個檔、有東西一直不知道該放哪——今晚就直接調整：\
         把檔案或段落搬到合適的位置，或把講同一件事的檔併成一個。不必先問。\n\
         　 **調整結構時不直接刪內容**：搬或併的過程中要拿掉的內容搬到 `{archive}/`（封存），\
         原處留一行指標寫它搬去哪（重複而只留一份的不算，那一份還在）。\
         搬或併之後，索引和其他檔裡指向舊位置的地方一起改。\n\
         　 今天沒有新的對話內容、或看過覺得現在的結構夠用，就不要動——不要為了改而改。\n\
         　 有搬或併，回報裡另起一行寫「{structure_label}：」加一句話（什麼搬到哪、什麼併進哪）——\
         這一行會原樣進給 owner 的夜間報告，不要寫進密碼、金鑰或對話原文。沒動就不要寫這一行。\n\
         　 ⚠️ **這幾件也會被程式量。** 你整理完之後 kage 會自己數三個數字寫進夜間報告\
         （只算納入版本控制、不在封存資料夾裡的 .md 檔）：重複段落數（整段文字一模一樣才算）、\
         沒被任何索引提到檔名的檔數（索引＝各資料夾的 INDEX.md 與 TLDR／SUMMARY／CONTEXT／FULL）、\
         今晚淨刪行數（搬進封存算刪）。\n\
         8. 分主題多次 commit。commit message 格式統一：標題一行寫「memory(層): 一句話重點」\
         （層＝日層／週彙整／月彙整／L2 等），標題用繁體中文且精簡，不要把整段摘要塞進標題；\
         細節與「為什麼」這樣改寫進 message body（標題後空一行）。\n\
         9. 每完成一層就立刻 commit，不要全部積在一起。\n\
         10. 若此倉有 origin remote，最後把 commit push 上去。推不上去，\
         回報裡另起一行寫「{reason_label}：」加一句話原因；你結束之後，夜間維護有開遠端同步時 kage 會再推一次\
         （一般推送，不強推）。\n\
         　 你判斷這個倉的提交**不該**推上遠端時，不要推，回報裡另起一行寫「{hold_label}：」加一句話原因——\
         kage 看到這一行就不會代推，之後每晚也不推，直到某一晚的整理回合在回報裡寫「{release_label}：」加一句話原因\
         （那之前每次整理都會提醒你）。\n\
         　 這兩行都會原樣進給 owner 的夜間報告，不要寫進密碼、金鑰或對話原文。\n\
         11. 絕對不要修改 memory/conversation-log.jsonl 本身（那是系統輪轉檔）。\n\
         完成後簡短回報你做了哪些整理。{rotation_note}",
        agent = agent_name,
        reason_label = unpushed::REASON_LABEL,
        hold_label = unpushed::HOLD_LABEL,
        release_label = unpushed::RELEASE_LABEL,
        archive = tidy_metrics::archive_dir(),
        structure_label = tidy_metrics::STRUCTURE_LABEL,
    );

    if existing_skills.is_empty() {
        out.push_str("\n\n你目前沒有任何 skill 可用。");
    } else {
        out.push_str("\n\n目前已經有的 skill（**不要重複做一個相似的**）：\n");
        for line in existing_skills {
            out.push_str(&format!("- {line}\n"));
        }
    }
    out
}

/// Skip reason for "working tree already clean and nobody spoke since the
/// last tidy" — referenced by the session-
/// reset decision, so it lives as a named constant instead of a stringly
/// comparison scattered across the file.
pub const CLEAN_TREE_REASON: &str = "沒有新的未提交變更，上次整理後也沒有新的對話";

/// Outcome of the wake step for one agent.
#[derive(Debug)]
pub enum WakeStep {
    /// Skipped without dispatching (reason is a short label).
    Skipped(&'static str),
    /// Dispatched a maintenance turn to the agent.
    Dispatched {
        /// Why the agent wants tonight's commits kept off the remote, if its
        /// reply says so.
        hold_reason: Option<String>,
        /// Why the agent says commits held back earlier can go, if its reply
        /// says so.
        release_reason: Option<String>,
        /// Why the agent did not push its commits, if its reply says so.
        push_reason: Option<String>,
        /// What the agent says it moved or merged, if its reply says so.
        structure_note: Option<String>,
    },
    /// Dispatch was attempted but failed (error string).
    Failed(String),
}

/// Whether tonight's run may reset the agent's conversation session.
/// Only when the operator opted in AND the session's content is safe to
/// drop: distillation succeeded, or the tree was already clean (nothing new
/// to distill — earlier nights already sedimented everything). A failed wake
/// or `wake_agent=false` leaves undistilled context in the session → keep it.
pub fn should_reset_session(spec: &MaintenanceSpec, wake: &WakeStep) -> bool {
    if !spec.reset_sessions {
        return false;
    }
    match wake {
        WakeStep::Dispatched { .. } => true,
        WakeStep::Skipped(reason) => *reason == CLEAN_TREE_REASON,
        WakeStep::Failed(_) => false,
    }
}

/// Most status lines quoted to the agent; the rest are summarised by folder.
const WAKE_FILES_SHOWN: usize = 40;

/// The part of the nightly prompt that names the files that woke the agent
/// (`porcelain`: one `XY path` line each) and what to do with every one.
pub fn wake_files_note(porcelain: &str) -> String {
    let lines: Vec<&str> = porcelain.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "\n\n== 這次叫醒你的檔 ==\n\
         kage 已先收好它自己寫的檔（對話紀錄、通知佇列等，不在下面、不用碰）。\
         下面是你的記憶倉裡還沒提交的，共 {} 個：\n",
        lines.len()
    );
    for l in lines.iter().take(WAKE_FILES_SHOWN) {
        out.push_str(&format!("- `{}`\n", l.trim_end()));
    }
    if lines.len() > WAKE_FILES_SHOWN {
        let rest: Vec<String> = lines[WAKE_FILES_SHOWN..]
            .iter()
            .map(|l| l.get(3..).unwrap_or(l).to_string())
            .collect();
        out.push_str(&format!("- …另有 {} 個（{}）\n", rest.len(), by_folder(&rest)));
    }
    out.push_str(&format!(
        "每個檔都要處理掉，不要留著：\n\
         1. 該留的：整理進記憶層或原地保留，然後提交。\n\
         2. 垃圾或暫存：刪掉。\n\
         3. 不該進版本紀錄的（金鑰、.env、大型產出、能重新產生的檔）：加進 .gitignore，回報時說明。\n\
         收工前跑 `git status --porcelain` 確認是空的；回報時逐檔（檔多就逐資料夾）寫你怎麼處理。\n\
         你沒處理掉的，kage 會在你結束後代為提交（單檔 {} MB、一晚 {} 個／{} MB 以內；像金鑰或 .env 的不提交），\
         沒提交的寫進早上的報告。",
        LEFTOVER_FILE_MAX_BYTES / (1024 * 1024),
        LEFTOVER_NIGHT_MAX_FILES,
        LEFTOVER_NIGHT_MAX_BYTES / (1024 * 1024)
    ));
    out
}

/// Longest a nightly turn may run. The nightly job holds every lane, so while
/// one of its turns is stuck — say on a permission card nobody is there to
/// press — all other scheduled work waits. A nightly turn that finishes takes
/// minutes, so this does not follow the (longer) ordinary turn limit.
const NIGHTLY_TURN_LIMIT: std::time::Duration = std::time::Duration::from_secs(3600);

/// Decide + (maybe) dispatch the maintenance turn. Pure decision on top of the
/// `porcelain` string so it is unit-testable without a real git repo:
/// dispatch requires `wake_agent` and one of: fresh git changes, conversation
/// since the last tidy (`new_talk`, the note that says so), or candidates.
/// `hold_note` (a request to keep commits off the remote is in force) wakes
/// nobody; a tidy turn that runs anyway is told, so it can renew or end it.
/// `pending` (rotations not yet sedimented) rides into the prompt so the turn
/// knows to catch up from the archive — see [`build_maintenance_prompt`].
pub async fn wake_if_dirty(
    spec: &MaintenanceSpec,
    agent: &LoadedAgent,
    porcelain: &str,
    dispatcher: &dyn AgentDispatcher,
    pending: &[PendingDistill],
    stray_prompt: Option<&str>,
    new_talk: Option<&str>,
    hold_note: Option<&str>,
) -> WakeStep {
    if !spec.wake_agent {
        return WakeStep::Skipped("wake_agent=false");
    }
    let dirty = needs_wake(porcelain);
    // A tidy turn: there are files to file away, or a conversation to read back.
    let tidy = dirty || new_talk.is_some();
    if !tidy && stray_prompt.is_none() {
        return WakeStep::Skipped(CLEAN_TREE_REASON);
    }
    let mut prompt = String::new();
    if tidy {
        let existing = existing_skill_lines(&agent.handle.repo_path);
        prompt = build_maintenance_prompt(&agent.handle.name, pending, &existing);
        prompt.push_str(&wake_files_note(porcelain));
        // Owed whether or not files woke the turn as well: the record of it
        // is cleared once this turn completes.
        if let Some(note) = new_talk {
            prompt.push_str(note);
        }
        if let Some(note) = hold_note {
            prompt.push_str(note);
        }
    }
    if let Some(check) = stray_prompt {
        if tidy {
            prompt.push_str("\n\n");
        }
        prompt.push_str(check);
    }
    match crate::bot::turn_control::capped(
        NIGHTLY_TURN_LIMIT,
        dispatcher.dispatch_ephemeral(agent, "owner", &prompt, spec.effort_level()),
    )
    .await
    {
        Ok(reply) => WakeStep::Dispatched {
            hold_reason: unpushed::hold_from_reply(&reply.text),
            release_reason: unpushed::release_from_reply(&reply.text),
            push_reason: unpushed::reason_from_reply(&reply.text),
            // Only a turn that was given the tidy prompt is asked for this line.
            structure_note: if tidy { tidy_metrics::structure_note_from_reply(&reply.text) } else { None },
        },
        Err(e) => WakeStep::Failed(e.to_string()),
    }
}

// --- git sync ------------------------------------------------------------

/// Result of the git-sync step for one repo.
#[derive(Debug, Clone)]
pub struct GitSyncResult {
    /// Human note for the summary report.
    pub note: String,
    /// True = conflict / failure — surfaces first (⚠) in the report.
    pub problem: bool,
}

/// Truncate to `max` chars (char-boundary-safe), appending `…` when cut. Used
/// to keep git stderr/stdout out-of-control output from bloating the report.
pub(super) fn truncate(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    }
}

fn humanize_dispatch_error(e: &str) -> Option<String> {
    // codex CLI, ChatGPT-account quota:
    //   "You've hit your usage limit. Upgrade to Pro (…) or try again at 12:25 PM."
    if e.contains("hit your usage limit") {
        let when = e.find("try again at ").and_then(|i| {
            let rest = &e[i + "try again at ".len()..];
            let end = rest.find(['.', '\n', ','])?;
            let w = rest[..end].trim();
            (!w.is_empty()).then(|| w.to_string())
        });
        return Some(match when {
            Some(w) => format!("OpenAI 額度已用完（{w} 恢復）"),
            None => "OpenAI 額度已用完".to_string(),
        });
    }
    // claude CLI quota: "Claude AI usage limit reached|1757222400" (epoch, TW time shown).
    if e.contains("usage limit reached") {
        let when = e
            .rsplit('|')
            .next()
            .and_then(|t| t.trim().parse::<i64>().ok())
            .and_then(|epoch| chrono::DateTime::<Utc>::from_timestamp(epoch, 0))
            .map(|dt| {
                dt.with_timezone(&taipei_offset())
                    .format("%m/%d %H:%M")
                    .to_string()
            });
        return Some(match when {
            Some(w) => format!("Claude 額度已用完（{w} 恢復）"),
            None => "Claude 額度已用完".to_string(),
        });
    }
    None
}

/// Run `git -C <repo> <args>`. `Ok(stdout)` on success, `Err(stderr|stdout)` on
/// non-zero exit or spawn failure.
pub(super) async fn run_git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .await
        .map_err(|e| format!("git spawn 失敗: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = if err.trim().is_empty() {
            String::from_utf8_lossy(&out.stdout).to_string()
        } else {
            err.to_string()
        };
        Err(err)
    }
}

/// [`run_git`] with extra environment variables (a throwaway index).
async fn run_git_env(repo: &Path, args: &[&str], env: &[(&str, &std::ffi::OsStr)]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    git_output(cmd.output().await)
}

/// [`run_git`] feeding `input` on stdin (`--pathspec-from-file=-`).
async fn run_git_stdin(repo: &Path, args: &[&str], input: &[u8]) -> Result<String, String> {
    use tokio::io::AsyncWriteExt;
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("git spawn 失敗: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(input)
            .await
            .map_err(|e| format!("git stdin 寫入失敗: {e}"))?;
    }
    git_output(child.wait_with_output().await)
}

fn git_output(out: std::io::Result<std::process::Output>) -> Result<String, String> {
    let out = out.map_err(|e| format!("git spawn 失敗: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        Err(if !err.trim().is_empty() {
            err.to_string()
        } else if !stdout.trim().is_empty() {
            stdout.to_string()
        } else {
            format!("git 失敗（{}），沒有輸出", out.status)
        })
    }
}

/// Why `repo` cannot be used as a git work tree, in git's own words, or
/// `None` when it can.
async fn git_repo_problem(repo: &Path) -> Option<String> {
    match run_git(repo, &["rev-parse", "--is-inside-work-tree"]).await {
        Ok(s) if s.trim() == "true" => None,
        Ok(_) => Some("不在 git 工作區內".to_string()),
        Err(e) => Some(e.trim().to_string()),
    }
}

/// Whether `repo` is inside a git work tree.
async fn is_git_repo(repo: &Path) -> bool {
    git_repo_problem(repo).await.is_none()
}

/// Wake-note reason when the folder is not a usable repository.
pub const NO_REPO_REASON: &str = "不是 git 倉，無法判斷有沒有新內容";
/// Wake-note reason when the work tree state could not be read.
pub const UNREADABLE_TREE_REASON: &str = "讀不到工作區狀態，無法判斷有沒有新內容";

/// Add one finding to the memory-repository note, keeping earlier ones.
fn push_repo_note(slot: &mut String, note: &str) {
    if !slot.is_empty() {
        slot.push('；');
    }
    slot.push_str(note);
}

/// fetch → (has upstream & behind & clean tree) → `merge --ff-only @{u}`.
/// Never resolves conflicts or force-updates; anything non-trivial becomes a
/// `problem` note the operator resolves by hand.
async fn git_sync(repo: &Path) -> GitSyncResult {
    if !is_git_repo(repo).await {
        return GitSyncResult {
            note: "非 git repo，略過同步".into(),
            problem: false,
        };
    }
    if let Err(e) = run_git(repo, &["fetch"]).await {
        return GitSyncResult {
            note: format!("fetch 失敗：{}", truncate(&e, 500)),
            problem: true,
        };
    }
    // No upstream configured → fetch-only, nothing to fast-forward.
    if !unpushed::has_upstream(repo).await {
        return GitSyncResult {
            note: "已 fetch（無 upstream，不 pull）".into(),
            problem: false,
        };
    }
    let (behind, ahead) = match unpushed::distance(repo, unpushed::UPSTREAM).await {
        Ok(distance) => distance,
        Err(e) => {
            return GitSyncResult {
                note: format!("算不出跟遠端差幾筆：{}", truncate(&e, 300)),
                problem: true,
            };
        }
    };
    if behind == 0 {
        return GitSyncResult {
            note: "已是最新".into(),
            problem: false,
        };
    }
    // Checked before the work tree: a clean tree would not help, a
    // fast-forward is impossible until the two sides are merged.
    if ahead > 0 {
        return GitSyncResult {
            note: format!("跟遠端分岔（遠端多 {behind} 筆、本機多 {ahead} 筆），ff-only 同步不了"),
            problem: true,
        };
    }
    let dirty = run_git(repo, &["status", "--porcelain"])
        .await
        .map(|s| !s.trim().is_empty())
        .unwrap_or(true);
    if dirty {
        return GitSyncResult {
            note: format!("落後 {behind} commit，但工作區有未提交變更，跳過 ff pull"),
            problem: true,
        };
    }
    match run_git(repo, &["merge", "--ff-only", "@{u}"]).await {
        Ok(_) => GitSyncResult {
            note: format!("已 ff pull（+{behind}）"),
            problem: false,
        },
        Err(e) => GitSyncResult {
            note: format!("ff pull 失敗：{}", truncate(&e, 500)),
            problem: true,
        },
    }
}

// --- per-agent orchestration + report -----------------------------------

/// Accumulated per-agent maintenance outcome, one line in the summary report.
#[derive(Debug, Clone, Default)]
pub struct AgentMaintenanceResult {
    /// Agent name.
    pub agent: String,
    /// Log-rotation note.
    pub rotate_note: String,
    /// Git-sync note.
    pub git_note: String,
    /// Wake note.
    pub wake_note: String,
    /// Session-reset note. Empty when `reset_sessions` is off (omitted from
    /// the summary line entirely).
    pub reset_note: String,
    /// Misplaced-skill note, empty when everything is where kage can load it.
    pub skill_note: String,
    /// Over-cap note from the post-tidy measurement, empty when within limits.
    ///
    /// Separate from `wake_note` on purpose: "已喚醒維護 turn" says the agent was
    /// asked, this says whether the asking worked.
    pub cap_note: String,
    /// Memory-repository note: the folder is not a usable git repository, the
    /// work tree could not be read, or kage's own commit failed. Empty when
    /// all three are fine.
    pub repo_note: String,
    /// Commits that are not on the remote: how many, since when and why.
    /// Listed every night until they are pushed.
    pub push_note: String,
    /// What kage did with files the agent left uncommitted after its nightly
    /// turn (committed for it / declined, with names), and how many stuck
    /// files from earlier nights it no longer wakes the agent for.
    pub leftover_note: String,
    /// Stray words removed from new log rows and classifications made tonight.
    pub stray_note: String,
    /// New messages that look like they carry a credential: how many and
    /// when, and how many could not be checked. Empty on a quiet night and
    /// when the check is off.
    pub credential_note: String,
    /// What the agent says it moved or merged during tonight's tidy, in its
    /// own words. Empty when it reported no change of structure.
    pub structure_note: String,
    /// Counted by kage after the tidy turn: duplicate paragraphs, files no
    /// index mentions, net lines deleted. Empty when no tidy turn ran.
    pub tidy_note: String,
    /// Why the memory-search index could not be brought up to date tonight.
    /// Empty when it was.
    pub search_note: String,
    /// True = any step hit a problem → line gets ⚠ and sorts first.
    pub problem: bool,
}

pub const TLDR_CAP: u64 =
    match crate::kokoro::reader::soft_limit(crate::kokoro::Depth::Tldr) {
        Some(v) => v as u64,
        None => u64::MAX,
    };
pub const SUMMARY_CAP: u64 =
    match crate::kokoro::reader::soft_limit(crate::kokoro::Depth::Summary) {
        Some(v) => v as u64,
        None => u64::MAX,
    };
pub const CONTEXT_CAP: u64 =
    match crate::kokoro::budget(crate::kokoro::Depth::Context) {
        Some(v) => v as u64,
        None => u64::MAX,
    };

/// What the four layers weighed after tonight's tidy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LayerSizes {
    pub tldr: u64,
    pub summary: u64,
    pub context: u64,
    pub full: u64,
}

/// Measure the layer files in `repo`. Missing files count as 0.
pub fn measure_layers(repo: &std::path::Path) -> LayerSizes {
    let get = |n: &str| {
        std::fs::metadata(repo.join(n))
            .map(|m| m.len())
            .unwrap_or(0)
    };
    LayerSizes {
        tldr: get("TLDR.md"),
        summary: get("SUMMARY.md"),
        context: get("CONTEXT.md"),
        full: get("FULL.md"),
    }
}

pub fn cap_violation(sizes: &LayerSizes) -> Option<String> {
    let mut over = Vec::new();
    if sizes.tldr > TLDR_CAP {
        over.push(format!("TLDR {}/{}", sizes.tldr, TLDR_CAP));
    }
    if sizes.summary > SUMMARY_CAP {
        over.push(format!("SUMMARY {}/{}", sizes.summary, SUMMARY_CAP));
    }
    if sizes.context > CONTEXT_CAP {
        over.push(format!("CONTEXT {}/{}（超出部分被靜默截斷）", sizes.context, CONTEXT_CAP));
    }
    if over.is_empty() {
        None
    } else {
        Some(over.join("、"))
    }
}

/// Mirror the assistant's memory and report review or commit problems.
async fn mirror_assistant_memory(
    spec: &MaintenanceSpec,
    agents: &[LoadedAgent],
    audit: &dyn AuditSink,
    main_agent: Option<&str>,
    data_dir: &Path,
    src: &Path,
    tonight: NaiveDate,
) -> Option<(String, bool)> {
    let name = spec.mirror_target(main_agent)?;
    let target = agents.iter().find(|a| a.handle.name == name)?;
    let repo = &target.handle.repo_path;
    let dest = repo_files::ASSISTANT_MIRROR.path(repo);
    let state = super::memory_sync::state_path(data_dir, repo);
    let mut report = super::memory_sync::sync(src, &dest, &state);
    super::memory_sync::count_review_nights(&mut report, &state, tonight);
    let mut note = report.note()?;

    let mut commit_errors = Vec::new();
    if !report.added.is_empty() || !report.updated.is_empty() {
        match mirror_commit_candidates(repo, &report).await {
            Ok((paths, staged)) => {
                if !staged.is_empty() {
                    commit_errors.push(format!(
                        "檔案已有暫存變更：{}",
                        staged.into_iter().collect::<Vec<_>>().join("、")
                    ));
                }
                if !paths.is_empty() {
                    let paths: Vec<_> = paths.iter().collect();
                    if let Err(e) = commit_paths(
                        repo,
                        &paths,
                        "chore(memory): update the assistant memory mirror",
                        "Record the files written by the nightly memory mirror.",
                    )
                    .await
                    {
                        commit_errors.push(e);
                    }
                }
            }
            Err(e) => commit_errors.push(e),
        }
    }
    if !commit_errors.is_empty() {
        note.push_str(&format!(
            "｜⚠ 鏡像提交未完成：{}",
            truncate(&commit_errors.join("、"), 200)
        ));
    }

    let clean =
        report.needs_review.is_empty() && report.state_error.is_none() && commit_errors.is_empty();
    audit_maint(
        audit,
        &target.handle.name,
        "memory_mirror",
        clean,
        serde_json::json!({
            "added": report.added.len(),
            "updated": report.updated.len(),
            "needs_review": report.needs_review,
            "review_nights": report.review_nights,
            "state_error": report.state_error,
            "commit_errors": commit_errors,
        }),
    );
    if !report.needs_review.is_empty() {
        warn!(
            target: "kage::cron",
            files = ?report.needs_review,
            "memory mirror left copies that need review"
        );
    }
    Some((note, !clean))
}

/// A staged change to a mirrored path (including the old side of a rename)
/// still belongs to the person who staged it.
async fn mirror_commit_candidates(
    repo: &Path,
    report: &super::memory_sync::SyncReport,
) -> Result<(Vec<DirtyPath>, std::collections::BTreeSet<String>), String> {
    if !run_git(repo, &["rev-parse", "--show-prefix"])
        .await?
        .trim()
        .is_empty()
    {
        return Err("鏡像目的地不是 Git 倉根目錄".into());
    }
    let folder = repo_files::ASSISTANT_MIRROR.rel;
    let written: std::collections::HashSet<_> = report
        .added
        .iter()
        .chain(&report.updated)
        .map(|name| format!("{folder}/{name}"))
        .collect();
    let dirty = dirty_paths(repo).await?;
    let staged: std::collections::BTreeSet<_> = dirty
        .iter()
        .filter(|d| d.code == " A" || !d.code.starts_with([' ', '?']))
        .flat_map(|d| {
            let old_path = d.orig.as_ref().filter(|_| d.code.starts_with('R'));
            std::iter::once(&d.path).chain(old_path)
        })
        .filter(|p| written.contains(*p))
        .cloned()
        .collect();
    let paths = dirty
        .into_iter()
        .filter(|d| {
            matches!(d.code.as_str(), "??" | " M" | " T")
                && written.contains(&d.path)
                && !staged.contains(&d.path)
                // Same credential filter as the other automatic commits; a
                // skipped file stays for the after-turn commit to decline.
                && std::fs::read(repo.join(&d.path)).is_ok_and(|c| !looks_secret(&d.path, &c))
        })
        .collect();
    Ok((paths, staged))
}

/// The local Claude login status and CLI versions from the nightly probe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoginProbe {
    /// `Some(true)` logged in, `Some(false)` logged out, `None` unreadable.
    pub logged_in: Option<bool>,
    /// `subscriptionType` when reported (e.g. `max`).
    pub subscription: String,
    /// Hard login expiry, when the CLI reports a valid `loginExpiresAt`.
    pub login_expires_at: Option<DateTime<Utc>>,
    /// Why the status could not be read, when `logged_in` is `None`.
    pub detail: String,
    /// `claude --version` first line, or a `?` marker.
    pub claude_version: String,
    /// `codex --version` first line, or a `?` marker.
    pub codex_version: String,
}

/// Parse the login fields in JSON from `claude auth status`.
pub fn parse_auth_status(stdout: &str) -> Result<LoginProbe, String> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim())
        .map_err(|e| format!("auth status 不是 JSON：{e}"))?;
    let logged_in = value
        .get("loggedIn")
        .and_then(|v| v.as_bool())
        .ok_or_else(|| "auth status 沒有 loggedIn 欄位".to_string())?;
    let subscription = value
        .get("subscriptionType")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let login_expires_at = value
        .get("loginExpiresAt")
        .and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.to_utc());
    Ok(LoginProbe {
        logged_in: Some(logged_in),
        subscription,
        login_expires_at,
        ..LoginProbe::default()
    })
}

/// `<bin> --version`, first line, with a bounded wait. Never fails the
/// probe: a missing binary is itself worth reporting.
async fn version_of(bin: &str) -> String {
    // std::process inside spawn_blocking on purpose: tokio::process leans on
    // a shared SIGCHLD driver, and under test load (several runtimes, one
    // child sleeping through its retry) a probe timed out waiting for a
    // reap that never came. A nightly one-off can afford a blocking thread.
    let bin = bin.to_string();
    let run = tokio::task::spawn_blocking(move || {
        std::process::Command::new(&bin).arg("--version").output()
    });
    match tokio::time::timeout(std::time::Duration::from_secs(10), run).await {
        Ok(Ok(Ok(out))) => {
            let text = String::from_utf8_lossy(&out.stdout);
            let first = text.lines().next().unwrap_or("").trim();
            if first.is_empty() {
                "?（無輸出）".to_string()
            } else {
                first.to_string()
            }
        }
        Ok(Ok(Err(e))) => format!("?（無法執行：{e}）"),
        Ok(Err(e)) => format!("?（探測執行緒失敗：{e}）"),
        Err(_) => "?（逾時）".to_string(),
    }
}

/// Run `claude auth status` plus the two `--version` calls.
pub async fn probe_claude_login(claude_bin: &str, codex_bin: &str) -> LoginProbe {
    let mut probe = LoginProbe::default();
    let bin = claude_bin.to_string();
    let run = tokio::task::spawn_blocking(move || {
        std::process::Command::new(&bin)
            .args(["auth", "status"])
            .output()
    });
    match tokio::time::timeout(std::time::Duration::from_secs(20), run).await {
        Ok(Ok(Ok(out))) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            match parse_auth_status(&stdout) {
                Ok(status) => probe = status,
                Err(why) => probe.detail = why,
            }
        }
        Ok(Ok(Err(e))) => probe.detail = format!("無法執行 claude auth status：{e}"),
        Ok(Err(e)) => probe.detail = format!("探測執行緒失敗：{e}"),
        Err(_) => probe.detail = "claude auth status 逾時（20s）".to_string(),
    }
    probe.claude_version = version_of(claude_bin).await;
    probe.codex_version = version_of(codex_bin).await;
    probe
}

/// `loginExpiresAt` is the latest end of the sign-in; the CLI says it can
/// end up to this long before that moment.
const CLAUDE_LOGIN_EARLY_END: TimeDelta = TimeDelta::days(3);
/// Start warning this long before the earliest possible end.
const CLAUDE_LOGIN_WARNING: TimeDelta = TimeDelta::days(3);

fn local_stamp(at: DateTime<Utc>) -> String {
    let local = at.with_timezone(&taipei_offset());
    let weekday = ["一", "二", "三", "四", "五", "六", "日"]
        [local.weekday().num_days_from_monday() as usize];
    format!("{}（{weekday}）{}", local.format("%m/%d"), local.format("%H:%M"))
}

fn countdown(left: TimeDelta) -> String {
    if left.num_days() > 0 {
        format!("還有 {} 天", left.num_days())
    } else if left.num_hours() > 0 {
        format!("還有 {} 小時", left.num_hours())
    } else if left.num_minutes() > 0 {
        format!("還有 {} 分鐘", left.num_minutes())
    } else {
        "不到 1 分鐘".into()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoginStatus {
    Unknown,
    Healthy,
    Expiring(DateTime<Utc>, TimeDelta),
    LoggedOut,
}

fn login_status(probe: &LoginProbe, now: DateTime<Utc>) -> LoginStatus {
    match (probe.logged_in, probe.login_expires_at) {
        (None, _) => LoginStatus::Unknown,
        (Some(false), _) => LoginStatus::LoggedOut,
        (Some(true), None) => LoginStatus::Healthy,
        (Some(true), Some(expires_at)) => {
            let remaining = expires_at - now;
            if remaining <= TimeDelta::zero() {
                LoginStatus::LoggedOut
            } else if remaining <= CLAUDE_LOGIN_EARLY_END + CLAUDE_LOGIN_WARNING {
                LoginStatus::Expiring(expires_at, remaining)
            } else {
                LoginStatus::Healthy
            }
        }
    }
}

fn login_line(probe: &LoginProbe, status: LoginStatus) -> String {
    let versions = format!(
        "CLI：claude {}／codex {}",
        probe.claude_version, probe.codex_version
    );
    match status {
        LoginStatus::LoggedOut => format!(
            "🔴 claude 登入已失效——今晚的喚醒與明早的排程都會失敗。\
             請在 Telegram 執行 /modelauth，選 Claude 完成重新登入。（{versions}）"
        ),
        LoginStatus::Healthy => {
            let plan = if probe.subscription.is_empty() {
                String::new()
            } else {
                format!("（{}）", probe.subscription)
            };
            let expiry = probe.login_expires_at.map_or_else(String::new, |at| {
                let date = |t: DateTime<Utc>| t.with_timezone(&taipei_offset()).format("%m/%d");
                format!("｜到期 {}～{}", date(at - CLAUDE_LOGIN_EARLY_END), date(at))
            });
            format!("🔑 claude 登入正常{plan}{expiry}｜{versions}")
        }
        LoginStatus::Expiring(expires_at, remaining) => {
            let latest = local_stamp(expires_at);
            let to_earliest = remaining - CLAUDE_LOGIN_EARLY_END;
            let when = if to_earliest > TimeDelta::zero() {
                format!(
                    "{}～{} 之間到期（最早{}）",
                    local_stamp(expires_at - CLAUDE_LOGIN_EARLY_END),
                    latest,
                    countdown(to_earliest),
                )
            } else {
                format!("{latest} 前隨時到期（最晚{}）", countdown(remaining))
            };
            format!(
                "🔑 Claude 登入將在 {when}。\
                 到期後所有回合會失敗。請在 Telegram 執行 /modelauth，選 Claude 重新登入。（{versions}）"
            )
        }
        LoginStatus::Unknown => format!("⚠ claude 登入狀態無法判讀：{}｜{versions}", probe.detail),
    }
}

/// Put warnings at the top and status information at the end.
pub fn place_login_line(report: &mut String, line: &str, at_top: bool) {
    if at_top {
        *report = format!("{line}\n\n{report}");
    } else {
        report.push('\n');
        report.push_str(line);
    }
}

fn bin_from_env(var: &str, fallback: &str) -> String {
    std::env::var(var)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

pub fn build_report(results: &[AgentMaintenanceResult]) -> String {
    if results.is_empty() {
        return "🌙 夜間記憶維護：沒有符合條件的 agent（清單為空或名稱不匹配）".to_string();
    }
    let (problems, oks): (Vec<_>, Vec<_>) = results.iter().partition(|r| r.problem);

    let mut out = format!("🌙 夜間記憶維護完成：{} 正常", oks.len());
    if !problems.is_empty() {
        out.push_str(&format!("．{} 問題", problems.len()));
    }

    fn push_field(out: &mut String, label: &str, value: &str) {
        if !value.is_empty() {
            out.push_str(&format!("\n・{label}：{value}"));
        }
    }
    for r in &problems {
        out.push_str(&format!("\n\n⚠ {}", r.agent));
        push_field(&mut out, "喚醒", &r.wake_note);
        push_field(&mut out, "輪轉", &r.rotate_note);
        push_field(&mut out, "同步", &r.git_note);
        push_field(&mut out, "推送", &r.push_note);
        push_field(&mut out, "記憶倉", &r.repo_note);
        push_field(&mut out, "未提交的檔", &r.leftover_note);
        push_field(&mut out, "怪字", &r.stray_note);
        push_field(&mut out, "疑似帳密", &r.credential_note);
        push_field(&mut out, "結構調整", &r.structure_note);
        push_field(&mut out, "整理量測", &r.tidy_note);
        push_field(&mut out, "搜尋索引", &r.search_note);
        push_field(&mut out, "session", &r.reset_note);
        push_field(&mut out, "🔴 超標", &r.cap_note);
        push_field(&mut out, "📄 skill 位置", &r.skill_note);
    }

    if !oks.is_empty() {
        out.push_str(&format!("\n\n✅ 正常 {} 個", oks.len()));
        // Group by wake note (plus what kage committed for the agent),
        // preserving first-seen order so the woken agents (listed before the
        // skipped ones in `results`) stay on top.
        let mut groups: Vec<(String, Vec<&str>)> = Vec::new();
        for r in &oks {
            let note = if r.leftover_note.is_empty() {
                r.wake_note.clone()
            } else {
                format!("{}；{}", r.wake_note, r.leftover_note)
            };
            match groups.iter_mut().find(|(n, _)| *n == note) {
                Some((_, names)) => names.push(&r.agent),
                None => groups.push((note, vec![&r.agent])),
            }
        }
        for (note, names) in groups {
            out.push_str(&format!("\n・{note}：{}", names.join("、")));
        }
        for r in oks {
            if !r.push_note.is_empty() {
                push_field(&mut out, "推送", &format!("{}｜{}", r.agent, r.push_note));
            }
            if !r.stray_note.is_empty() {
                push_field(&mut out, "怪字", &format!("{}｜{}", r.agent, r.stray_note));
            }
            if !r.structure_note.is_empty() {
                push_field(&mut out, "結構調整", &format!("{}｜{}", r.agent, r.structure_note));
            }
            if !r.tidy_note.is_empty() {
                push_field(&mut out, "整理量測", &format!("{}｜{}", r.agent, r.tidy_note));
            }
        }
    }
    out
}

fn audit_maint(
    audit: &dyn AuditSink,
    agent: &str,
    action: &str,
    ok: bool,
    detail: serde_json::Value,
) {
    let _ = audit.append(&AuditEvent {
        ts: Utc::now(),
        event_type: if ok {
            EventType::Dispatch
        } else {
            EventType::Anomaly
        },
        agent: Some(agent.to_string()),
        source_role: Some("cron".to_string()),
        data: serde_json::json!({
            "kind": "maintenance",
            "action": action,
            "detail": detail,
        }),
    });
}

/// Filter `all` by `spec.agents` (empty = every agent). Preserves order.
fn select_agents<'a>(spec: &MaintenanceSpec, all: &'a [LoadedAgent]) -> Vec<&'a LoadedAgent> {
    if spec.agents.is_empty() {
        all.iter().collect()
    } else {
        all.iter()
            .filter(|a| spec.agents.contains(&a.handle.name))
            .collect()
    }
}

/// Put commits that are not on the remote into `res`, and flag the agent when
/// they are stuck.
async fn note_unpushed(
    res: &mut AgentMaintenanceResult,
    repo: &Path,
    turn: unpushed::Turn<'_>,
    pushed: &unpushed::Pushed,
    audit: &dyn AuditSink,
    now: DateTime<Utc>,
) {
    let state = unpushed::inspect(repo).await;
    let Some(found) = unpushed::finding(&state, turn, pushed, now.timestamp()) else {
        return;
    };
    let counts = match &state {
        unpushed::PushState::Ahead(u) => serde_json::json!({ "ahead": u.ahead, "behind": u.behind, "oldest": u.oldest }),
        _ => serde_json::Value::Null,
    };
    audit_maint(
        audit,
        &res.agent,
        "unpushed_commits",
        !found.problem,
        serde_json::json!({ "note": found.note, "counts": counts }),
    );
    res.push_note = found.note;
    res.problem |= found.problem;
}

/// Run the three maintenance steps for one agent repo. No TG send here (so the
/// per-agent logic stays testable without a live Bot); the caller aggregates
/// the results and sends one report.
async fn run_agent_maintenance(
    spec: &MaintenanceSpec,
    agent: &LoadedAgent,
    dispatcher: &dyn AgentDispatcher,
    audit: &dyn AuditSink,
    now_tw: DateTime<FixedOffset>,
    data_dir: &Path,
) -> AgentMaintenanceResult {
    let name = agent.handle.name.clone();
    let repo = agent.handle.repo_path.clone();
    let mut res = AgentMaintenanceResult {
        agent: name.clone(),
        ..Default::default()
    };

    // On purpose — skip for tonight rather than wait or retry: a running turn
    // can last hours and would hold up every agent after this one, and the
    // session cannot be reset under it. The tidy stays owed for a later night.
    let Some(_agent_turn) = crate::bot::agent_turn::try_acquire(&agent.handle) else {
        res.wake_note = "對話正在處理中，本次維護略過".into();
        res.reset_note = "保留使用中的 session".into();
        // The conversation so far is still owed a tidy on a later night.
        record_owed_talk(
            &repo,
            newest_spoken_at(&repo_files::CONVERSATION_LOG.path(&repo)),
            now_tw.with_timezone(&Utc),
        )
        .await;
        // A credential finding still owed from an undelivered report rides
        // on tonight's report too; the check itself waits for a free night.
        if spec.credential_check {
            let owed = credential_check::owed(data_dir, &name);
            if !owed.is_empty() {
                res.credential_note = owed;
                res.problem = true;
            }
        }
        // Reading is safe while the turn runs, and a busy agent must not hide
        // commits that have been stuck for days.
        // Nothing is pushed while the agent's own turn is working in the repo.
        // A request to hold made on an earlier night is still listed.
        let held = unpushed::load_hold(&repo);
        let turn = held.as_ref().map_or(unpushed::Turn::NotAsked, unpushed::Turn::Held);
        note_unpushed(&mut res, &repo, turn, &unpushed::Pushed::NotTried, audit, Utc::now()).await;
        return res;
    };

    // Read new rows before rotation can move them out of the live log.
    let mut stray_scan = match super::stray_tokens::Scan::run(data_dir, &name, &repo) {
        Ok(scan) => Some(scan),
        Err(error) => {
            warn!(target: "kage::cron", agent = %name, %error, "could not scan stray tokens");
            None
        }
    };

    // Mark-only: new messages that look like they carry a credential get a
    // line in the report. Nothing is held back — the log is the record of
    // what was said, and it is rotated and committed as on any night.
    if spec.credential_check {
        let note = match credential_check::Fresh::read(data_dir, &name, &repo, Utc::now()) {
            Ok(fresh) => {
                let binary = crate::router::factory::claude_binary();
                let found = credential_check::run(credential_check::DISPATCHER, &binary, &name, &fresh.spoken).await;
                if let Some(found) = &found {
                    audit_maint(audit, &name, "credential_check", false, found.detail.clone());
                }
                // The place in the log moves only now: a run cut short while
                // the model was being asked reads these messages again. What
                // was found is saved with it until a report has gone out.
                let (note, saved) = fresh.done(found.map(|found| found.note));
                if let Err(error) = saved {
                    warn!(target: "kage::cron", agent = %name, %error, "credential check: place not saved, tonight's messages are read again next time");
                }
                note
            }
            Err(error) => {
                audit_maint(audit, &name, "credential_check", false, serde_json::json!({ "error": error.to_string() }));
                "今晚沒檢查：讀不到新訊息".to_string()
            }
        };
        if !note.is_empty() {
            res.credential_note = note;
            res.problem = true;
        }
    }

    // a. log rotation — so the wake turn never reads a bloated log.
    // Every rotation is recorded in the persistent pending-distill marker:
    // same-night rotation may archive same-day, not-yet-sedimented lines, and
    // the catch-up instruction must survive a failed/skipped wake — it rides
    // on every night's prompt until a wake succeeds and clears the marker.
    let log_path = repo_files::CONVERSATION_LOG.path(&repo);
    // Put the conversation on record as owed a tidy before anything else:
    // rotation can move the day's rows out of the live log, and whatever
    // happens to the rest of the night — a turn that fails, a run cut short —
    // it stays owed until a tidy completes.
    let (tidy_record, owed_talk_at) =
        record_owed_talk(&repo, newest_spoken_at(&log_path), now_tw.with_timezone(&Utc)).await;
    let month = now_tw.format("%Y-%m").to_string();
    let mut pending_fallback: Option<PendingDistill> = None;
    match rotate_conversation_log(
        &log_path,
        spec.log_rotate_kb.saturating_mul(1024),
        spec.log_keep_tail_lines,
        &month,
    ) {
        Ok(Some(o)) => {
            res.rotate_note = format!("移 {} 行→archive，活檔留 {} 行", o.archived_lines, o.kept_lines);
            audit_maint(
                audit,
                &name,
                "log_rotate",
                true,
                serde_json::json!({ "archived": o.archived_lines, "kept": o.kept_lines }),
            );
            let rotated_at = now_tw.to_rfc3339();
            if let Err(e) = append_pending_distill(&repo, &o, &rotated_at) {
                // Marker write failed — still deliver tonight's note in-memory
                // so the common case (wake succeeds tonight) is not degraded.
                warn!(
                    target: "kage::cron",
                    agent = %name,
                    "pending-distill marker write failed (note delivered in-memory only tonight): {e}"
                );
                pending_fallback = Some(PendingDistill {
                    archive_path: o.archive_path.clone(),
                    archived_lines: o.archived_lines,
                    rotated_at,
                });
            }
        }
        Ok(None) => res.rotate_note = "未輪轉".into(),
        Err(e) => {
            res.rotate_note = format!("輪轉失敗：{e}");
            res.problem = true;
            audit_maint(audit, &name, "log_rotate", false, serde_json::json!({ "error": e.to_string() }));
        }
    }

    // a2. The folder has to be a usable git repository. Everything below that
    //     asks "is there new material" reads the work tree; when there is no
    //     work tree the honest answer is "unknown", and unknown is reported —
    //     it used to read as an empty status, i.e. a clean tree, every night.
    let repo_problem = git_repo_problem(&repo).await;
    if let Some(e) = &repo_problem {
        push_repo_note(
            &mut res.repo_note,
            &format!(
                "這個資料夾不是可用的 git 倉，記憶變更沒有版本紀錄（{}）",
                truncate(e, 200)
            ),
        );
        res.problem = true;
        audit_maint(audit, &name, "memory_repo", false, serde_json::json!({ "error": e }));
    }

    // b. git sync.
    if spec.git_sync {
        let gs = git_sync(&repo).await;
        res.git_note = gs.note.clone();
        if gs.problem {
            res.problem = true;
        }
        audit_maint(
            audit,
            &name,
            "git_sync",
            !gs.problem,
            serde_json::json!({ "note": gs.note }),
        );
    } else {
        res.git_note = "git_sync=false".into();
    }

    // b2. A request to keep commits off the remote, made on an earlier night
    //     and still in force: tonight's tidy, if one runs, is told and decides
    //     again. With every commit of its branch on the remote there is
    //     nothing left to hold back and it ends here — looked at before kage
    //     commits its own records below, which are new commits and go out as
    //     usual.
    let mut held_before = if repo_problem.is_none() { unpushed::load_hold(&repo) } else { None };
    let spent = match &held_before {
        Some(hold) => unpushed::hold_is_spent(&repo, hold).await,
        None => false,
    };
    if spent {
        if let Err(e) = unpushed::store_hold(&repo, None) {
            warn!(target: "kage::cron", agent = %name, "could not end the request to hold pushes: {e}");
        }
        held_before = None;
    }

    // c-1. kage's scratch files (notices, markers, temporary copies) never
    //      count and never reach version control. Listed in the local exclude
    //      file every night; untracked when an earlier commit picked one up —
    //      a tracked notice queue shows as changed or deleted every night, and
    //      that alone used to wake the agent night after night.
    if repo_problem.is_none() {
        match keep_scratch_out_of_git(&repo).await {
            Ok(untracked) if !untracked.is_empty() => {
                audit_maint(audit, &name, "scratch_untracked", true, serde_json::json!({ "paths": untracked }));
            }
            Ok(_) => {}
            Err(e) => {
                push_repo_note(
                    &mut res.repo_note,
                    &format!("kage 的暫存檔沒能排除在版本紀錄外：{}", truncate(&e, 300)),
                );
                res.problem = true;
                audit_maint(audit, &name, "scratch_untracked", false, serde_json::json!({ "error": e }));
            }
        }
    }

    let own_commit = if repo_problem.is_none() {
        commit_own_log(&repo).await
    } else {
        // Already reported above; there is no repository to commit into.
        None
    };
    if let Some(e) = own_commit {
        push_repo_note(
            &mut res.repo_note,
            &format!("kage 自己的紀錄（對話紀錄等）提交失敗，還沒進版本紀錄：{}", truncate(&e, 300)),
        );
        res.problem = true;
        audit_maint(audit, &name, "commit_own_log", false, serde_json::json!({ "error": e }));
    }

    // c. Wake for fresh work or eligible stray words. An unreadable tree is
    //    reported as a problem and the turn is skipped.
    //
    //    New material = uncommitted paths, minus kage's scratch files (also
    //    excluded above; filtered again in case the exclude file could not be
    //    written), minus files kage already declined to commit on an earlier
    //    night and that have not changed since — those were reported once and
    //    do not wake anyone again.
    let mut unknown_tree: Option<&'static str> = None;
    let dirty: Vec<DirtyPath> = if repo_problem.is_some() {
        unknown_tree = Some(NO_REPO_REASON);
        Vec::new()
    } else {
        match dirty_paths(&repo).await {
            Ok(d) => d.into_iter().filter(|d| !repo_files::is_scratch(&d.path)).collect(),
            Err(e) => {
                unknown_tree = Some(UNREADABLE_TREE_REASON);
                push_repo_note(
                    &mut res.repo_note,
                    &format!("讀不到工作區狀態：{}", truncate(&e, 300)),
                );
                res.problem = true;
                audit_maint(audit, &name, "work_tree_status", false, serde_json::json!({ "error": e }));
                Vec::new()
            }
        }
    };
    let stuck_before = load_stuck(&repo);
    // A file declined only for the batch size stays parked while the batch
    // is still too big; once it shrinks, everything is weighed again.
    // Counted over what would actually be committed, as the limit is.
    let over_cap_now = {
        let tangled = entangled(&dirty);
        let candidates: Vec<&DirtyPath> =
            dirty.iter().filter(|d| per_file_decline(&repo, d, &tangled).is_none()).collect();
        candidates.len() > LEFTOVER_NIGHT_MAX_FILES
            || candidates.iter().map(|d| regular_file_len(&repo, &d.path)).sum::<u64>() > LEFTOVER_NIGHT_MAX_BYTES
    };
    let (still_stuck, fresh): (Vec<&DirtyPath>, Vec<&DirtyPath>) = dirty.iter().partition(|d| {
        let now = fingerprint(&repo, d);
        stuck_before.get(&d.path).is_some_and(|fp| match fp.strip_prefix(TOO_MANY_MARK) {
            Some(rest) => over_cap_now && rest == now,
            None => *fp == now,
        })
    });
    let reasons: Vec<String> = fresh.iter().map(|d| d.path.clone()).collect();
    // Status letters kept in front, as git prints them, so even a name made
    // of spaces still reads as a change.
    let fresh_status: String = fresh.iter().map(|d| format!("{} {}\n", d.code, d.path)).collect();
    let mut pending = load_pending_distill(&repo);
    if let Some(p) = pending_fallback {
        pending.push(p);
    }
    let stray_prompt = stray_scan.as_ref().and_then(|scan| {
        if unknown_tree.is_none() { scan.prompt() } else { None }
    });
    // Where the tidy starts from, for the line count afterwards.
    let head_before = if repo_problem.is_none() { tidy_metrics::head(&repo).await } else { None };
    // Somebody spoke since the last tidy: the day's conversation is read back
    // even when the agent left nothing uncommitted.
    let new_talk = owed_talk_at.filter(|_| unknown_tree.is_none()).map(new_talk_note);
    // Whether tonight's turn, if one runs, is the tidy (and not only the
    // stray-word check).
    let tidy_asked = !reasons.is_empty() || new_talk.is_some();
    let hold_note = held_before.as_ref().map(unpushed::hold_note);
    let wake = wake_if_dirty(
        spec,
        agent,
        &fresh_status,
        dispatcher,
        &pending,
        stray_prompt.as_deref(),
        new_talk.as_deref(),
        hold_note.as_deref(),
    )
    .await;
    if let Some(scan) = &mut stray_scan {
        let decisions = if matches!(wake, WakeStep::Dispatched { .. }) && stray_prompt.is_some() {
            scan.finish(&repo)
        } else {
            super::stray_tokens::Decisions::default()
        };
        res.stray_note = decisions.report(scan.removed);
    }
    // A request to hold that the look at the remote had nothing to say about.
    let mut hold_unlisted: Option<unpushed::Hold> = None;
    // Did the commits reach the remote? Asked after the turn, which was told
    // to push, and before kage commits leftovers, which wait for the next one.
    if repo_problem.is_none() {
        // The stray-word check alone does not ask for a push, and the prompt
        // asks for one to `origin` only.
        let told = tidy_asked && unpushed::has_origin(&repo).await;
        let turn = match &wake {
            WakeStep::Dispatched { push_reason, .. } if told => {
                unpushed::Turn::Asked(push_reason.as_deref())
            }
            _ => unpushed::Turn::NotAsked,
        };
        // The turn may ask for the commits to stay here. The request stays
        // in force on later nights — also the ones without a turn, when
        // nobody could repeat it — until a turn says they can go. A turn
        // that says nothing about it leaves it in force: forgetting must
        // not send out what was asked to stay.
        let (asked_tonight, released) = match &wake {
            // Only the tidy turn is told a request is in force, so only its
            // word ends one.
            WakeStep::Dispatched { hold_reason, release_reason, .. } => {
                (hold_reason.as_deref(), release_reason.as_deref().filter(|_| tidy_asked))
            }
            _ => (None, None),
        };
        if let (Some(hold), Some(why), None) = (&held_before, released, asked_tonight) {
            audit_maint(
                audit,
                &name,
                "push_hold_ended",
                true,
                serde_json::json!({ "held_since": hold.since, "reason": why }),
            );
        }
        let branch = unpushed::current_branch(&repo).await;
        let held =
            unpushed::hold_after(held_before.as_ref(), asked_tonight, released.is_some(), Utc::now(), branch.as_deref());
        let turn = held.as_ref().map_or(turn, unpushed::Turn::Held);
        // kage sends what is still only here: the turn's commits when its own
        // push did not go through, and kage's own on a night without a turn.
        // Part of syncing with the remote, so `git_sync` switches it off too.
        let pushed = if spec.git_sync && held.is_none() {
            unpushed::push(&repo).await
        } else {
            unpushed::Pushed::NotTried
        };
        match &pushed {
            unpushed::Pushed::NotTried => {}
            unpushed::Pushed::Done(commits) => {
                audit_maint(audit, &name, "push", true, serde_json::json!({ "commits": commits }));
            }
            unpushed::Pushed::Withheld(files) => {
                audit_maint(audit, &name, "push", false, serde_json::json!({ "withheld": files.iter().take(50).collect::<Vec<_>>() }));
            }
            unpushed::Pushed::Failed(error) => {
                audit_maint(audit, &name, "push", false, serde_json::json!({ "error": error }));
            }
        }
        note_unpushed(&mut res, &repo, turn, &pushed, audit, Utc::now()).await;
        if let Some(hold) = &held {
            audit_maint(
                audit,
                &name,
                "push",
                false,
                serde_json::json!({ "held_since": hold.since, "reason": hold.reason }),
            );
        }
        if held != held_before
            && let Err(e) = unpushed::store_hold(&repo, held.as_ref())
        {
            warn!(
                target: "kage::cron",
                agent = %name,
                "could not record the request to hold pushes (it may not be in force tomorrow night): {e}"
            );
        }
        // Asked to hold while nothing was only here yet: no line was written
        // above. kage may still commit for the turn below; see there.
        hold_unlisted = held.filter(|_| res.push_note.is_empty());
    }
    // Files still stuck after tonight, with their fingerprints. Without a
    // dispatched turn nothing new is declined: keep the ones still stuck and
    // unchanged, forget the rest (a changed one is new material again).
    let mut stuck_after: std::collections::BTreeMap<String, String> = still_stuck
        .iter()
        .filter_map(|d| stuck_before.get(&d.path).map(|fp| (d.path.clone(), fp.clone())))
        .collect();
    match &wake {
        WakeStep::Dispatched { .. } => {
            let reason = if !reasons.is_empty() {
                name_files(&reasons)
            } else if new_talk.is_some() {
                "上次整理後有新的對話".into()
            } else {
                "怪字檢查".into()
            };
            res.wake_note = format!("已喚醒維護 turn（原因：{reason}）");
            audit_maint(
                audit,
                &name,
                "wake_agent",
                true,
                serde_json::json!({
                    "dispatched": true,
                    "reason_count": reasons.len(),
                    "reasons": reasons.iter().take(50).collect::<Vec<_>>(),
                    "stray_token_check": stray_prompt.is_some(),
                    "new_conversation": new_talk.is_some(),
                }),
            );
            // The tidy has covered the conversation up to the newest row seen
            // (new talk always makes the turn a tidy, whatever else woke it):
            // nothing is owed any more. On every other path the record keeps
            // what is owed, for the next night.
            if new_talk.is_some()
                && let Some(through) = owed_talk_at
                && let Err(e) = save_tidy_record(
                    &repo,
                    &TidyRecord { tidied_through: through.max(tidy_record.tidied_through), owed: None },
                )
            {
                warn!(
                    target: "kage::cron",
                    agent = %name,
                    "could not record how far the tidy reached (the agent may be woken again for the same conversation): {e}"
                );
            }
            // Maintenance turn ran to completion — the archived lines have had
            // their catch-up chance; clear the marker so future prompts stay
            // clean. Failure to clear only means a redundant note tomorrow.
            if tidy_asked && let Err(e) = clear_pending_distill(&repo) {
                warn!(
                    target: "kage::cron",
                    agent = %name,
                    "pending-distill marker clear failed (tomorrow's prompt will repeat the note): {e}"
                );
            }

            // c1. Look again once the turn is over. Whatever the agent left
            //     uncommitted, kage commits for it — within limits, and never
            //     anything that looks like a credential. What it declines is
            //     reported by name the first night only.
            match dirty_paths(&repo).await {
                Ok(after) => {
                    let after: Vec<DirtyPath> =
                        after.into_iter().filter(|d| !repo_files::is_scratch(&d.path)).collect();
                    let done = commit_leftovers(&repo, &after).await;
                    // A refused commit is not "stuck": it is retried (and
                    // reported) until git accepts it.
                    let fingerprint_of = |p: &str| match after.iter().find(|d| d.path == p) {
                        Some(d) => fingerprint(&repo, d),
                        None => format!("|{}", file_fingerprint(&repo, p)),
                    };
                    stuck_after = done
                        .declined
                        .iter()
                        .filter(|(_, why)| !matches!(why, Declined::CommitFailed(_)))
                        .map(|(p, why)| {
                            let fp = fingerprint_of(p);
                            let mark = if *why == Declined::TooMany { TOO_MANY_MARK } else { "" };
                            (p.clone(), format!("{mark}{fp}"))
                        })
                        .collect();
                    let new_declines: Vec<&(String, Declined)> = done
                        .declined
                        .iter()
                        .filter(|(p, _)| stuck_after.get(p).is_none() || stuck_before.get(p) != stuck_after.get(p))
                        .collect();
                    let mut notes: Vec<String> = Vec::new();
                    if !done.committed.is_empty() {
                        notes.push(format!(
                            "kage 代提交 {} 個：{}",
                            done.committed.len(),
                            name_files(&done.committed)
                        ));
                    }
                    let mut kinds: Vec<String> = Vec::new();
                    for (_, why) in &new_declines {
                        let label = why.label();
                        if !kinds.contains(&label) {
                            kinds.push(label);
                        }
                    }
                    for label in kinds {
                        let paths: Vec<String> = new_declines
                            .iter()
                            .filter(|(_, w)| w.label() == label)
                            .map(|(p, _)| p.clone())
                            .collect();
                        let detail = if paths.len() > 3 {
                            format!("{}（{}）", name_files(&paths), by_folder(&paths))
                        } else {
                            name_files(&paths)
                        };
                        notes.push(format!("沒有代提交（{label}）：{detail}"));
                    }
                    if !new_declines.is_empty() {
                        // Reported tonight, not again while unchanged.
                        res.problem = true;
                    }
                    res.leftover_note = notes.join("；");
                    audit_maint(
                        audit,
                        &name,
                        "commit_leftovers",
                        new_declines.is_empty(),
                        serde_json::json!({
                            "committed_count": done.committed.len(),
                            "committed": done.committed.iter().take(100).collect::<Vec<_>>(),
                            "declined_count": done.declined.len(),
                            "declined_new": new_declines
                                .iter()
                                .take(100)
                                .map(|(p, w)| serde_json::json!({ "path": p, "why": w.label() }))
                                .collect::<Vec<_>>(),
                        }),
                    );
                }
                Err(e) => {
                    push_repo_note(
                        &mut res.repo_note,
                        &format!("整理回合結束後讀不到工作區狀態，沒有代提交：{}", truncate(&e, 300)),
                    );
                    res.problem = true;
                    audit_maint(audit, &name, "commit_leftovers", false, serde_json::json!({ "error": e }));
                }
            }
        }
        WakeStep::Skipped(reason) => {
            res.wake_note = format!("未喚醒（{}）", unknown_tree.unwrap_or(reason));
            if !still_stuck.is_empty() {
                res.leftover_note = format!(
                    "{} 個之前回報過、kage 沒代提交的檔仍未提交，沒有變動，不再喚醒",
                    still_stuck.len()
                );
            }
        }
        WakeStep::Failed(e) => {
            // Owner-facing line: recognised vendor errors become one actionable
            // sentence; unknown shapes fall back to a (shorter) raw dump. The
            // audit event below keeps the full text either way.
            res.wake_note = match humanize_dispatch_error(e) {
                Some(human) => format!("喚醒失敗——{human}"),
                None => format!("喚醒失敗：{}", truncate(e, 300)),
            };
            res.problem = true;
            audit_maint(
                audit,
                &name,
                "wake_agent",
                false,
                serde_json::json!({ "error": e, "reasons": reasons.iter().take(50).collect::<Vec<_>>() }),
            );
        }
    }
    if repo_problem.is_none() && unknown_tree.is_none() {
        save_stuck(&repo, &stuck_after);
    }
    // What kage committed for the turn after the look at the remote is held
    // back by its request as well: the report says so the same night, not
    // only from the next one on.
    if let Some(hold) = &hold_unlisted {
        note_unpushed(&mut res, &repo, unpushed::Turn::Held(hold), &unpushed::Pushed::NotTried, audit, Utc::now())
            .await;
    }

    // c1b. Bring the memory-search index up to date with the files as they
    // stand after the turn. The index lives outside the repository and only
    // the search command reads it, so a failure here is one line in the
    // report and nothing else: the steps below run either way, and the next
    // night tries again.
    // A folder that is not a repository was already reported above.
    if repo_problem.is_none() {
        match refresh_search_index(data_dir, &name, &repo, now_tw).await {
            Ok(stats) => {
                if let Some(note) = search_index_note(&stats) {
                    res.search_note = note;
                    res.problem = true;
                }
                audit_maint(audit, &name, "search_index", stats.unreadable == 0, serde_json::json!({
                    "files": stats.files, "passages": stats.passages,
                    "resplit": stats.resplit, "removed": stats.removed,
                    "oversized": stats.oversized, "unreadable": stats.unreadable,
                }));
            }
            Err(e) => {
                res.search_note = format!("沒有更新（搜尋仍可用，會當場重讀改過的檔）：{}", truncate(&e, 200));
                res.problem = true;
                audit_maint(audit, &name, "search_index", false, serde_json::json!({ "error": e }));
            }
        }
    }

    // c2. Weigh the result. The tidy has run; this is the only step that finds
    // out whether it worked.
    let sizes = measure_layers(&repo);
    if let Some(note) = cap_violation(&sizes) {
        res.cap_note = note.clone();
        res.problem = true;
        warn!(
            target: "kage::cron",
            agent = %name,
            tldr = sizes.tldr,
            summary = sizes.summary,
            "memory layers are still over the soft cap after the nightly tidy"
        );
        audit_maint(audit, &name, "layer_caps", false, serde_json::json!({
            "tldr": sizes.tldr, "summary": sizes.summary,
            "context": sizes.context, "full": sizes.full,
        }));
    } else {
        audit_maint(audit, &name, "layer_caps", true, serde_json::json!({
            "tldr": sizes.tldr, "summary": sizes.summary,
        }));
    }

    // c2b. Count what the tidy left behind: duplicate paragraphs, files no
    // index mentions, net lines deleted (definitions in `tidy_metrics`).
    // Taken only after a turn that was given the tidy prompt; on other
    // nights nothing changed and the numbers would only repeat.
    //
    // Reported as information, never as a problem. Some duplicates are the
    // normal state of a memory repository, and flagging them would put every
    // agent in the problem list every night.
    if let WakeStep::Dispatched { structure_note, .. } = &wake
        && tidy_asked
    {
        res.structure_note = structure_note.clone().unwrap_or_default();
        match tidy_metrics::measure(&repo, head_before.as_deref()).await {
            Ok(m) => {
                res.tidy_note = m.report_line();
                audit_maint(audit, &name, "tidy_metrics", true, serde_json::json!({
                    "duplicate_paragraphs": m.duplicate_paragraphs,
                    "unindexed_files": m.unindexed_files,
                    "net_deleted_lines": m.net_deleted_lines,
                    "partial": m.partial,
                }));
            }
            Err(e) => {
                res.tidy_note = format!("量不到：{}", truncate(&e, 200));
                audit_maint(audit, &name, "tidy_metrics", false, serde_json::json!({ "error": e }));
            }
        }
    }

    let misplaced = crate::cron::skill_audit::find_misplaced(&repo);
    if !misplaced.is_empty() {
        res.skill_note = misplaced
            .iter()
            .map(|m| m.relative.display().to_string())
            .collect::<Vec<_>>()
            .join("、");
        res.problem = true;
        audit_maint(audit, &name, "skill_misplaced", false, serde_json::json!({
            "paths": misplaced.iter().map(|m| m.relative.display().to_string()).collect::<Vec<_>>(),
        }));
        if spec.wake_agent {
            let prompt = crate::cron::skill_audit::wake_prompt(&misplaced);
            if let Err(e) = crate::bot::turn_control::capped(
                NIGHTLY_TURN_LIMIT,
                dispatcher.dispatch_ephemeral(agent, "owner", &prompt, spec.effort_level()),
            )
            .await
            {
                warn!(
                    target: "kage::cron",
                    agent = %name, error = %e,
                    "could not ask the agent about its misplaced skills"
                );
            }
        }
    }

    // d. session reset — caps the persistent session's replayed history at
    // one day. Gated on a safe distillation state (see should_reset_session).
    if should_reset_session(spec, &wake) {
        match dispatcher.reset_session(agent).await {
            Ok(()) => {
                res.reset_note = "已重置".into();
                audit_maint(audit, &name, "session_reset", true, serde_json::json!({ "reset": true }));
            }
            Err(e) => {
                res.reset_note = format!("重置失敗：{}", truncate(&e.to_string(), 200));
                res.problem = true;
                audit_maint(
                    audit,
                    &name,
                    "session_reset",
                    false,
                    serde_json::json!({ "error": e.to_string() }),
                );
            }
        }
    } else if spec.reset_sessions {
        res.reset_note = "未重置（本晚蒸餾未成功，session 保留）".into();
    }

    res
}

/// The report line for an index that was written but is not complete.
fn search_index_note(stats: &crate::memsearch::store::ScanStats) -> Option<String> {
    (stats.unreadable > 0).then(|| format!("有 {} 個檔讀不到，沿用上次索引裡的內容，隔晚再讀", stats.unreadable))
}

/// Re-split what changed in `repo` and store its passages for the search
/// command, under `<data_dir>/memsearch-index/<agent>/`. Reads files and runs
/// `git ls-files`; off the async threads because both block.
async fn refresh_search_index(
    data_dir: &Path,
    agent: &str,
    repo: &Path,
    now_tw: DateTime<FixedOffset>,
) -> Result<crate::memsearch::store::ScanStats, String> {
    let index = crate::memsearch::store::index_dir(data_dir, agent);
    let repo = repo.to_path_buf();
    let stamp = now_tw.format("%Y-%m-%d %H:%M").to_string();
    tokio::task::spawn_blocking(move || crate::memsearch::store::refresh(&repo, &index, &stamp))
        .await
        .map_err(|e| format!("索引工作中斷：{e}"))?
}

/// Top-level maintenance run: iterate the selected agents, then send ONE
/// summary to the owner's supervisor thread, in numbered parts when it is too
/// long for one message. A single agent's failure never aborts the batch.
/// `supervisor_thread_id` picks the forum thread; a `None` / non-positive value
/// posts to the group's General topic.
#[allow(clippy::too_many_arguments)]
/// Returns whether the run and any requested report completed without problems.
pub async fn run_maintenance(
    spec: &MaintenanceSpec,
    agents: &[LoadedAgent],
    dispatcher: &dyn AgentDispatcher,
    bot: &crate::bot::outbound::Tg,
    owner_chat_id: i64,
    supervisor_thread_id: Option<i64>,
    audit: &dyn AuditSink,
    main_agent: Option<&str>,
    data_dir: &std::path::Path,
) -> bool {
    let probe_login = async {
        let claude_bin = bin_from_env("CLAUDE_BIN", "claude");
        let codex_bin = bin_from_env("CODEX_BIN", "codex");
        probe_claude_login(&claude_bin, &codex_bin).await
    };
    let target = SendTarget {
        chat_id: ChatId(owner_chat_id),
        thread_id: supervisor_thread_id
            .and_then(|tid| i32::try_from(tid).ok())
            .filter(|tid| *tid > 0),
        reply_to: None,
    };
    let (target, sender) = (&target, &TgSender::new(bot.clone()));
    run_maintenance_with(
        spec,
        agents,
        dispatcher,
        audit,
        main_agent,
        data_dir,
        super::memory_sync::default_source().as_deref(),
        probe_login,
        |report: String| async move {
            if let Err(e) = sender.send_single(target, &report).await {
                warn!(
                    target: "kage::cron",
                    "maintenance summary send failed (refused text is parked for retry): {e}"
                );
                return false;
            }
            true
        },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_maintenance_with<Sent: std::future::Future<Output = bool>>(
    spec: &MaintenanceSpec,
    agents: &[LoadedAgent],
    dispatcher: &dyn AgentDispatcher,
    audit: &dyn AuditSink,
    main_agent: Option<&str>,
    data_dir: &Path,
    mirror_src: Option<&Path>,
    probe_login: impl std::future::Future<Output = LoginProbe>,
    mut send_report: impl FnMut(String) -> Sent,
) -> bool {
    let now_tw = Utc::now().with_timezone(&taipei_offset());
    let targets = select_agents(spec, agents);
    info!(
        target: "kage::cron",
        agents = targets.len(),
        "nightly maintenance start"
    );

    let mut results = Vec::with_capacity(targets.len());
    for agent in targets {
        let r = run_agent_maintenance(spec, agent, dispatcher, audit, now_tw, data_dir).await;
        results.push(r);
    }

    // Mirror once, after the per-agent maintenance runs.
    let mirror = match mirror_src {
        Some(src) => {
            mirror_assistant_memory(spec, agents, audit, main_agent, data_dir, src, now_tw.date_naive()).await
        }
        None => None,
    };
    let (mirror_note, mirror_problem) =
        mirror.map_or((None, false), |(note, problem)| (Some(note), problem));

    let mut report = build_report(&results);
    if let Some(note) = mirror_note {
        // A mirror problem goes above the headline: under it, the count of
        // healthy agents reads as "nothing to do".
        let line = if mirror_problem { format!("⚠ {note}") } else { note };
        place_login_line(&mut report, &line, mirror_problem);
    }

    // Independent of whether an agent's memory wake succeeded. This is a
    // fixed, bounded program, never an LLM deciding which user files to delete.
    let mut cleanup_failed = false;
    if spec.disk_cleanup {
        match super::disk_cleanup::run().await {
            Ok(cleanup) => {
                // Something it set out to remove is still there: a problem.
                cleanup_failed = cleanup.failed() > 0;
                audit_maint(audit, "kage", "disk_cleanup", !cleanup_failed, serde_json::json!(cleanup));
                report.push_str(&format!("\n{}", cleanup.summary()));
            }
            Err(detail) => {
                cleanup_failed = true;
                audit_maint(audit, "kage", "disk_cleanup", false, serde_json::json!({"detail": detail}));
                report.push_str(&format!("\n🧹 磁碟清理未完成：{detail}"));
            }
        }
    }

    let probe = probe_login.await;
    let login_status = login_status(&probe, Utc::now());
    let logged_out = login_status == LoginStatus::LoggedOut;
    let login_expiring = matches!(login_status, LoginStatus::Expiring(_, _));
    if logged_out {
        warn!(
            target: "kage::cron",
            "claude login is dead — nightly wakes and morning briefs will fail until /modelauth"
        );
    }
    audit_maint(
        audit,
        "kage",
        "login_probe",
        !logged_out,
        serde_json::json!({
            "logged_in": probe.logged_in,
            "subscription": probe.subscription,
            "claude_version": probe.claude_version,
            "codex_version": probe.codex_version,
            "detail": probe.detail,
        }),
    );
    let login = login_line(&probe, login_status);
    if !login_expiring {
        place_login_line(&mut report, &login, logged_out);
    }
    let mut low_space = false;
    let mut space_unreadable = false;
    match super::disk_cleanup::free_space(data_dir) {
        Ok((free, total)) => {
            let line = super::disk_cleanup::low_space_line(free, total, spec.disk_warn_free_gib);
            audit_maint(
                audit,
                "kage",
                "disk_space",
                line.is_none(),
                serde_json::json!({
                    "free_bytes": free,
                    "total_bytes": total,
                    "warn_free_gib": spec.disk_warn_free_gib,
                }),
            );
            if let Some(line) = line {
                low_space = true;
                place_login_line(&mut report, &line, true);
            }
        }
        Err(e) => {
            space_unreadable = true;
            audit_maint(
                audit,
                "kage",
                "disk_space",
                false,
                serde_json::json!({"detail": e}),
            );
            report.push_str(&format!("\n⚠️ 無法讀取剩餘空間：{e}"));
        }
    }
    if login_expiring {
        // Keep the reauthentication reminder above any disk-space warning.
        place_login_line(&mut report, &login, true);
    }
    let signals = NightlySignals {
        agent_problem: results.iter().any(|r| r.problem),
        mirror_problem,
        cleanup_failed,
        logged_out,
        login_expiring,
        low_space,
        space_unreadable,
    };
    if !should_send_report(spec.report, &signals) {
        audit_maint(
            audit,
            "kage",
            "report_skipped",
            true,
            serde_json::json!({"mode": "on_problem"}),
        );
        info!(target: "kage::cron", "nightly report skipped: no problems");
        return !signals.any();
    }
    let mut delivered = true;
    for report in split_numbered(&report, MAX_CHARS_PER_MSG) {
        delivered &= send_report(report).await;
    }
    if delivered {
        // The report carried them: credential findings kept for it are let
        // go. Undelivered, they ride on the next night's report.
        for r in results.iter().filter(|r| !r.credential_note.is_empty()) {
            if let Err(error) = credential_check::reported(data_dir, &r.agent, &r.credential_note) {
                warn!(target: "kage::cron", agent = %r.agent, %error, "credential check: delivered finding not cleared, it is reported again");
            }
        }
    }
    delivered && !signals.any()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentHandle;
    use crate::bot::dispatcher::{AgentResponse, DispatchError};
    use crate::config::BoundarySpec;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;

    fn agent_at(name: &str, repo: PathBuf) -> LoadedAgent {
        LoadedAgent {
            handle: AgentHandle {
                name: name.into(),
                repo_path: repo,
            },
            boundary: BoundarySpec::default(),
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        }
    }

    fn pd(path: &str, lines: usize, at: &str) -> PendingDistill {
        PendingDistill {
            archive_path: PathBuf::from(path),
            archived_lines: lines,
            rotated_at: at.into(),
        }
    }

    #[test]
    fn prompt_without_pending_has_no_catchup_note() {
        let p = build_maintenance_prompt("財務", &[], &[]);
        assert!(p.contains("「財務」agent"));
        assert!(!p.contains("輪轉批次"), "no pending → no catch-up note:\n{p}");
    }

    #[test]
    fn prompt_with_pending_lists_every_batch() {
        let pending = vec![
            pd("/repo/memory/archive/conversation-log-2026-07.jsonl", 250, "2026-07-16T03:00:05+08:00"),
            pd("/repo/memory/archive/conversation-log-2026-08.jsonl", 90, "2026-08-02T03:00:04+08:00"),
        ];
        let p = build_maintenance_prompt("財務", &pending, &[]);
        assert!(p.contains("250 行"), "first batch line count:\n{p}");
        assert!(p.contains("conversation-log-2026-07.jsonl"), "first path:\n{p}");
        assert!(p.contains("conversation-log-2026-08.jsonl"), "second path (failed-wake carryover):\n{p}");
        assert!(p.contains("補齊"), "instructs catching up before sedimenting:\n{p}");
    }

    #[test]
    fn prompt_with_zero_line_pending_has_no_catchup_note() {
        let p = build_maintenance_prompt("財務", &[pd("/x", 0, "t")], &[]);
        assert!(!p.contains("輪轉批次"), "zero archived lines → no note:\n{p}");
    }

    #[test]
    fn prompt_states_unified_commit_format() {
        // Every agent's distillation should follow one commit convention
        // (subject `memory(層): …`, details in the body) so the git log is
        // consistent and searchable across all agent repos.
        let p = build_maintenance_prompt("財務", &[], &[]);
        assert!(p.contains("memory(層):"), "unified commit subject format present:\n{p}");
        assert!(p.contains("body"), "instructs details go in the commit body:\n{p}");
    }

    #[test]
    fn pending_distill_marker_roundtrip_accumulates_and_clears() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        // Missing marker = empty.
        assert!(load_pending_distill(repo).is_empty());

        // First rotation appends; a second (e.g. next night after a failed
        // wake) accumulates rather than overwrites.
        let o1 = RotateOutcome {
            archived_lines: 250,
            kept_lines: 50,
            archive_path: repo.join("memory/archive/conversation-log-2026-07.jsonl"),
        };
        let o2 = RotateOutcome {
            archived_lines: 90,
            kept_lines: 50,
            archive_path: repo.join("memory/archive/conversation-log-2026-08.jsonl"),
        };
        append_pending_distill(repo, &o1, "2026-07-16T03:00:05+08:00").unwrap();
        let list = append_pending_distill(repo, &o2, "2026-08-02T03:00:04+08:00").unwrap();
        assert_eq!(list.len(), 2);
        let loaded = load_pending_distill(repo);
        assert_eq!(loaded, list);
        assert_eq!(loaded[0].archived_lines, 250);
        assert_eq!(loaded[1].archived_lines, 90);

        // Successful wake clears; clearing an already-missing marker is fine.
        clear_pending_distill(repo).unwrap();
        assert!(load_pending_distill(repo).is_empty());
        clear_pending_distill(repo).unwrap();
    }

    #[test]
    fn pending_distill_corrupt_marker_treated_as_empty() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        let marker = repo.join("memory/archive/.pending-distill.json");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, "not json {{{").unwrap();
        assert!(load_pending_distill(repo).is_empty());
    }

    /// Dispatcher that counts how many times it was invoked.
    struct CountingDispatcher {
        calls: AtomicUsize,
    }
    impl CountingDispatcher {
        fn new() -> Self {
            Self {
                calls: AtomicUsize::new(0),
            }
        }
        fn count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }
    #[async_trait::async_trait]
    impl AgentDispatcher for CountingDispatcher {
        async fn dispatch(
            &self,
            _a: &LoadedAgent,
            _r: &str,
            _t: &str,
        ) -> Result<AgentResponse, DispatchError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(AgentResponse::text_only("done"))
        }
    }

    // --- MaintenanceSpec defaults -----------------------------------------

    #[test]
    fn maintenance_spec_default_values() {
        let s = MaintenanceSpec::default();
        assert!(s.agents.is_empty());
        assert!(s.git_sync);
        assert_eq!(s.log_rotate_kb, 200);
        assert_eq!(s.log_keep_tail_lines, 50);
        assert!(s.wake_agent);
        assert_eq!(s.effort, 3);
        assert_eq!(s.effort_level(), EffortLevel::L3);
    }

    #[test]
    fn maintenance_spec_empty_yaml_block_is_all_defaults() {
        // `maintenance: {}` must fill every field from its serde default.
        let s: MaintenanceSpec = serde_yaml::from_str("{}").unwrap();
        assert_eq!(s, MaintenanceSpec::default());
    }

    #[test]
    fn effort_out_of_range_clamps_to_default() {
        let mut s = MaintenanceSpec::default();
        s.effort = 9;
        assert_eq!(s.effort_level(), EffortLevel::default());
    }

    // --- log rotation ------------------------------------------------------

    /// Build a jsonl file of `n` lines each `line_bytes` long (plus newline).
    fn write_log(path: &Path, n: usize, line_bytes: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut body = String::new();
        for i in 0..n {
            let filler = "x".repeat(line_bytes.saturating_sub(10));
            body.push_str(&format!("{{\"i\":{i:05},\"d\":\"{filler}\"}}\n"));
        }
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn rotate_moves_head_keeps_tail_and_conserves_lines() {
        let dir = tempdir().unwrap();
        let log = dir.path().join("memory").join("conversation-log.jsonl");
        // 3000 lines × ~100 bytes ≈ 300KB, well over a 200KB threshold.
        write_log(&log, 3000, 100);
        let total_before = std::fs::read_to_string(&log).unwrap().lines().count();

        let out = rotate_conversation_log(&log, 200 * 1024, 50, "2026-07")
            .unwrap()
            .expect("should rotate");
        assert_eq!(out.kept_lines, 50);
        assert_eq!(out.archived_lines, total_before - 50);

        // Live file now holds exactly the tail 50 lines.
        let live = std::fs::read_to_string(&log).unwrap();
        assert_eq!(live.lines().count(), 50, "live file keeps tail N");
        // Last line preserved (tail 50 → the very last original line survives).
        assert!(live.lines().last().unwrap().contains("\"i\":02999"));

        // Archive holds the rest; line count conserved across both files.
        let archive = std::fs::read_to_string(&out.archive_path).unwrap();
        assert_eq!(archive.lines().count(), total_before - 50);
        assert_eq!(
            live.lines().count() + archive.lines().count(),
            total_before,
            "no line lost"
        );
        // First archived line is the original head.
        assert!(archive.lines().next().unwrap().contains("\"i\":00000"));
    }

    #[test]
    fn rotate_noop_below_threshold() {
        let dir = tempdir().unwrap();
        let log = dir.path().join("memory").join("conversation-log.jsonl");
        write_log(&log, 10, 50); // ~500 bytes, under 200KB
        let before = std::fs::read_to_string(&log).unwrap();
        let out = rotate_conversation_log(&log, 200 * 1024, 50, "2026-07").unwrap();
        assert!(out.is_none());
        // File untouched.
        assert_eq!(std::fs::read_to_string(&log).unwrap(), before);
        // No archive dir created.
        assert!(!log.parent().unwrap().join("archive").exists());
    }

    #[test]
    fn rotate_disabled_when_threshold_zero() {
        let dir = tempdir().unwrap();
        let log = dir.path().join("memory").join("conversation-log.jsonl");
        write_log(&log, 5000, 100); // huge
        let out = rotate_conversation_log(&log, 0, 50, "2026-07").unwrap();
        assert!(out.is_none(), "threshold 0 disables rotation");
    }

    #[test]
    fn rotate_noop_when_missing_file() {
        let dir = tempdir().unwrap();
        let log = dir.path().join("memory").join("conversation-log.jsonl");
        let out = rotate_conversation_log(&log, 200 * 1024, 50, "2026-07").unwrap();
        assert!(out.is_none());
    }

    #[test]
    fn rotate_noop_when_fewer_lines_than_tail() {
        let dir = tempdir().unwrap();
        let log = dir.path().join("memory").join("conversation-log.jsonl");
        // Over the byte threshold but only 20 lines and we must keep 50.
        write_log(&log, 20, 20_000); // 20 lines × 20KB = 400KB > threshold
        let out = rotate_conversation_log(&log, 200 * 1024, 50, "2026-07").unwrap();
        assert!(out.is_none(), "can't archive without eating the tail");
    }

    #[test]
    fn rotate_appends_to_existing_monthly_archive() {
        let dir = tempdir().unwrap();
        let log = dir.path().join("memory").join("conversation-log.jsonl");
        let archive = dir
            .path()
            .join("memory")
            .join("archive")
            .join("conversation-log-2026-07.jsonl");
        std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
        std::fs::write(&archive, "PRIOR\n").unwrap();

        write_log(&log, 3000, 100);
        let out = rotate_conversation_log(&log, 200 * 1024, 50, "2026-07")
            .unwrap()
            .unwrap();
        let archive_body = std::fs::read_to_string(&out.archive_path).unwrap();
        assert!(archive_body.starts_with("PRIOR\n"), "appends, not overwrites");
        assert_eq!(archive_body.lines().count(), 1 + out.archived_lines);
    }

    // --- wake decision -----------------------------------------------------


    #[test]
    fn the_log_is_committed_before_the_dirty_check() {
        let src = include_str!("maintenance.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];

        let commit = body
            .find("commit_own_log(&repo).await")
            .expect("夜間流程必須提交 kage 自己的 log");
        let check = body
            .find("match dirty_paths(&repo).await")
            .expect("dirty 判斷應該還在");
        assert!(
            commit < check,
            "提交要排在 dirty 判斷之前，否則今晚照樣被喚醒"
        );
    }

    #[test]
    fn the_log_stays_in_version_control() {
        assert!(
            repo_files::is_record("memory/conversation-log.jsonl"),
            "流水帳必須在 kage 負責提交的清單裡"
        );
        // 只看非測試段落：測試自己的註解會提到這些字，拿整份原始碼比對會
        // 自打嘴巴（第一版就是這樣紅的）。
        let src = include_str!("maintenance.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        assert!(
            body.contains("commit_own_log"),
            "解法必須是「kage 自己提交」"
        );
        // 排除清單（.git/info/exclude）只放 kage 的暫存檔；流水帳絕不能在裡面。
        // （叫醒提示會叫 agent 把金鑰、大型產出加進 .gitignore——那是 agent 的檔，
        // 不是流水帳，所以這裡不再整份禁「gitignore」這個字。）
        assert!(
            !repo_files::is_scratch(repo_files::CONVERSATION_LOG.rel)
                && !repo_files::exclude_lines()
                    .iter()
                    .any(|l| *l == format!("/{}", repo_files::CONVERSATION_LOG.rel)),
            "不該用忽略的方式處理——那等於丟掉第四層的歷史"
        );
        assert!(
            body.contains("絕對不要修改 memory/conversation-log.jsonl 本身"),
            "叫醒提示仍要叫 agent 別碰流水帳"
        );
    }
    #[test]
    fn needs_wake_only_on_dirty() {
        assert!(!needs_wake(""));
        assert!(!needs_wake("   \n  "));
        assert!(needs_wake(" M memory/TLDR.md"));
        assert!(needs_wake("?? new.md\n"));
    }

    #[tokio::test]
    async fn wake_skipped_when_wake_agent_false_never_dispatches() {
        let d = CountingDispatcher::new();
        let mut spec = MaintenanceSpec::default();
        spec.wake_agent = false;
        let a = agent_at("財務", PathBuf::from("/tmp"));
        // Dirty tree, but wake_agent=false must still skip.
        let step = wake_if_dirty(&spec, &a, " M foo.md", &d, &[], None, None, None).await;
        assert!(matches!(step, WakeStep::Skipped(_)));
        assert_eq!(d.count(), 0, "must NOT dispatch when wake_agent=false");
    }

    #[tokio::test]
    async fn wake_skipped_when_clean_never_dispatches() {
        let d = CountingDispatcher::new();
        let spec = MaintenanceSpec::default(); // wake_agent=true
        let a = agent_at("財務", PathBuf::from("/tmp"));
        let step = wake_if_dirty(&spec, &a, "   ", &d, &[], None, None, None).await;
        assert!(matches!(step, WakeStep::Skipped(_)));
        assert_eq!(d.count(), 0, "clean tree → no dispatch");
    }

    #[tokio::test]
    async fn wake_dispatches_when_dirty() {
        let d = CountingDispatcher::new();
        let spec = MaintenanceSpec::default();
        let a = agent_at("財務", PathBuf::from("/tmp"));
        let step = wake_if_dirty(&spec, &a, " M memory/SUMMARY.md", &d, &[], None, None, None).await;
        assert!(matches!(step, WakeStep::Dispatched { .. }));
        assert_eq!(d.count(), 1, "dirty tree → one dispatch");
    }

    // --- report assembly ---------------------------------------------------

    fn result(agent: &str, problem: bool) -> AgentMaintenanceResult {
        AgentMaintenanceResult {
            agent: agent.into(),
            rotate_note: "未輪轉".into(),
            git_note: "已是最新".into(),
            wake_note: "未喚醒（無未提交變更）".into(),
            reset_note: String::new(),
            cap_note: String::new(),
            skill_note: String::new(),
            repo_note: String::new(),
            push_note: String::new(),
            leftover_note: String::new(),
            stray_note: String::new(),
            credential_note: String::new(),
            structure_note: String::new(),
            tidy_note: String::new(),
            search_note: String::new(),
            problem,
        }
    }

    // --- memory repository health -----------------------------------------
    //
    // The wake decision reads the work tree. When that cannot be read at all
    // the answer is "unknown", which must surface as a problem instead of
    // being folded into "nothing to do".

    struct NullAudit;
    impl AuditSink for NullAudit {
        fn append(&self, _event: &AuditEvent) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn now_tw() -> DateTime<FixedOffset> {
        chrono::Utc::now().with_timezone(&FixedOffset::east_opt(8 * 3600).unwrap())
    }

    fn tonight() -> NaiveDate {
        NaiveDate::from_ymd_opt(2030, 1, 1).unwrap()
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A repository with one commit, its own identity, and an uncommitted
    /// line in the conversation log — what kage finds on an ordinary night.
    fn repo_with_a_new_log_line(dir: &Path) {
        std::fs::create_dir_all(dir.join("memory/archive")).unwrap();
        std::fs::write(dir.join("memory/archive/.gitkeep"), "").unwrap();
        std::fs::write(dir.join("memory/conversation-log.jsonl"), "{}\n").unwrap();
        git(dir, &["init", "--quiet"]);
        git(dir, &["config", "--local", "user.name", "Test Runner"]);
        git(dir, &["config", "--local", "user.email", "runner@example.invalid"]);
        git(dir, &["config", "--local", "commit.gpgsign", "false"]);
        let hooks = dir.join(".git/hooks");
        git(dir, &["config", "--local", "core.hooksPath", hooks.to_str().unwrap()]);
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "--quiet", "-m", "init"]);
        std::fs::write(dir.join("memory/conversation-log.jsonl"), "{}\n{}\n").unwrap();
    }

    fn quiet_spec() -> MaintenanceSpec {
        let mut spec = MaintenanceSpec::default();
        spec.git_sync = false;
        spec.reset_sessions = false;
        spec
    }

    async fn run_maintenance_fixture(
        spec: &MaintenanceSpec,
        agent: &LoadedAgent,
        dispatcher: &dyn AgentDispatcher,
        audit: &dyn AuditSink,
        now: DateTime<FixedOffset>,
    ) -> AgentMaintenanceResult {
        let data = tempdir().unwrap();
        run_agent_maintenance(spec, agent, dispatcher, audit, now, data.path()).await
    }

    #[tokio::test]
    async fn a_folder_that_is_not_a_git_repo_is_a_problem_not_a_clean_tree() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        std::fs::write(dir.path().join("memory/conversation-log.jsonl"), "{}\n").unwrap();
        let d = CountingDispatcher::new();
        let a = agent_at("no-repo-agent", dir.path().to_path_buf());

        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;

        assert!(res.problem, "an agent without a repository must be flagged: {res:?}");
        assert!(res.repo_note.contains("git 倉"), "{res:?}");
        assert!(
            !res.wake_note.contains(CLEAN_TREE_REASON),
            "unknown is not clean: {}",
            res.wake_note
        );
        assert_eq!(d.count(), 0, "nothing to base a wake on");
        let report = build_report(&[res]);
        assert!(report.contains("⚠ no-repo-agent"), "{report}");
        assert!(report.contains("記憶倉"), "the report names the reason: {report}");
    }

    #[tokio::test]
    async fn a_failed_own_commit_reaches_the_report() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        let hook = dir.path().join(".git/hooks/pre-commit");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\necho refused by test hook >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let d = CountingDispatcher::new();
        let a = agent_at("commit-fails-agent", dir.path().to_path_buf());

        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;

        assert_eq!(git(dir.path(), &["rev-list", "--count", "HEAD"]), "1", "the commit did fail");
        assert!(res.problem, "a failed commit must be flagged: {res:?}");
        assert!(res.repo_note.contains("提交失敗"), "{res:?}");
        assert!(res.repo_note.contains("refused by test hook"), "git's own words: {res:?}");
        let report = build_report(&[res]);
        assert!(report.contains("⚠ commit-fails-agent") && report.contains("提交失敗"), "{report}");
    }

    #[tokio::test]
    async fn an_unreadable_work_tree_is_a_problem_not_a_clean_tree() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::write(dir.path().join(".git/index"), "not an index").unwrap();
        let d = CountingDispatcher::new();
        let a = agent_at("broken-index-agent", dir.path().to_path_buf());

        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;

        assert!(res.problem, "{res:?}");
        assert!(res.repo_note.contains("工作區狀態"), "{res:?}");
        assert!(!res.wake_note.contains(CLEAN_TREE_REASON), "{}", res.wake_note);
    }

    /// Inside the repository's own metadata folder git answers "false", not
    /// an error. That is still not a work tree.
    #[tokio::test]
    async fn a_path_git_knows_but_that_is_not_a_work_tree_is_not_usable() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        assert_eq!(git_repo_problem(dir.path()).await, None);
        let inside = git_repo_problem(&dir.path().join(".git")).await;
        assert!(inside.is_some(), "the metadata folder is not a work tree");
    }

    /// The sync step keeps its own, quieter wording for a folder without a
    /// repository, and still recognises a real one.
    #[tokio::test]
    async fn the_sync_step_tells_a_repo_from_a_plain_folder() {
        let plain = tempdir().unwrap();
        let got = git_sync(plain.path()).await;
        assert!(got.note.contains("非 git repo"), "{}", got.note);
        assert!(!got.problem);

        let repo = tempdir().unwrap();
        repo_with_a_new_log_line(repo.path());
        let got = git_sync(repo.path()).await;
        assert!(!got.note.contains("非 git repo"), "{}", got.note);
    }

    #[test]
    fn repo_findings_are_joined_not_overwritten() {
        let mut slot = String::new();
        push_repo_note(&mut slot, "first");
        assert_eq!(slot, "first");
        push_repo_note(&mut slot, "second");
        assert_eq!(slot, "first；second");
    }

    /// A repository that has a log but has never rotated one into the archive:
    /// the log must still be committed, not dropped because the other path
    /// kage owns does not exist yet.
    #[tokio::test]
    async fn the_log_is_committed_before_any_archive_exists() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        git(dir.path(), &["rm", "-r", "--quiet", "memory/archive"]);
        git(dir.path(), &["commit", "--quiet", "-m", "no archive yet"]);
        assert!(!dir.path().join("memory/archive").exists());
        let d = CountingDispatcher::new();
        let a = agent_at("no-archive-agent", dir.path().to_path_buf());

        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;

        assert_eq!(git(dir.path(), &["rev-list", "--count", "HEAD"]), "3", "kage committed its log");
        assert_eq!(git(dir.path(), &["status", "--porcelain"]), "");
        assert!(!res.problem, "{res:?}");
        assert_eq!(d.count(), 0, "kage's own log is not new material for the agent");
    }

    /// kage commits its own bookkeeping and nothing else: a change the agent
    /// staged stays staged and still wakes the agent.
    #[tokio::test]
    async fn the_own_commit_leaves_the_agents_staged_changes_alone() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::write(dir.path().join("SUMMARY.md"), "new material\n").unwrap();
        git(dir.path(), &["add", "SUMMARY.md"]);
        let d = CountingDispatcher::new();
        let a = agent_at("staged-work-agent", dir.path().to_path_buf());

        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;

        assert_eq!(
            git(dir.path(), &["show", "--name-only", "--format=", "HEAD~1"]),
            "memory/conversation-log.jsonl",
            "only kage's own file is in kage's commit"
        );
        assert_eq!(d.count(), 1, "the agent's own change is still new material: {res:?}");
        assert!(res.wake_note.contains("SUMMARY.md"), "the reason is named: {res:?}");
        // The turn left it uncommitted, so kage committed it afterwards — on
        // its own, in a commit of its own.
        assert_eq!(git(dir.path(), &["show", "--name-only", "--format=", "HEAD"]), "SUMMARY.md");
        assert_eq!(git(dir.path(), &["rev-list", "--count", "HEAD"]), "3");
    }

    /// Staging refused (here: the index is locked) is a failed commit too.
    #[tokio::test]
    async fn a_refused_staging_reaches_the_report() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::write(dir.path().join(".git/index.lock"), "").unwrap();
        let d = CountingDispatcher::new();
        let a = agent_at("locked-index-agent", dir.path().to_path_buf());

        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;

        assert!(res.problem, "{res:?}");
        assert!(res.repo_note.contains("提交失敗"), "{res:?}");
    }

    /// The control: an ordinary night stays quiet and the log gets committed.
    #[tokio::test]
    async fn a_healthy_repo_is_committed_and_not_flagged() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        let d = CountingDispatcher::new();
        let a = agent_at("healthy-agent", dir.path().to_path_buf());

        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;

        assert!(!res.problem, "{res:?}");
        assert_eq!(res.repo_note, "");
        assert_eq!(git(dir.path(), &["rev-list", "--count", "HEAD"]), "2", "kage committed its log");
        assert!(res.wake_note.contains(CLEAN_TREE_REASON), "{}", res.wake_note);
        assert_eq!(d.count(), 0);
    }


    #[test]
    fn measures_the_four_layers_and_treats_missing_as_zero() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("TLDR.md"), "x".repeat(12)).unwrap();
        std::fs::write(dir.path().join("SUMMARY.md"), "y".repeat(34)).unwrap();
        let s = measure_layers(dir.path());
        assert_eq!(s.tldr, 12);
        assert_eq!(s.summary, 34);
        assert_eq!(s.context, 0, "a missing layer is 0, not an error");
        assert_eq!(s.full, 0);
    }

    #[test]
    fn cap_violation_names_the_layer_and_both_numbers() {
        assert_eq!(
            cap_violation(&LayerSizes {
                tldr: 4000,
                summary: 12000,
                context: 16000,
                ..Default::default()
            }),
            None,
            "exactly at the cap is within the cap"
        );
        let note = cap_violation(&LayerSizes { tldr: 4044, summary: 11999, ..Default::default() })
            .expect("4044 > 4000 must be reported");
        assert!(note.contains("4044") && note.contains("4000"), "got: {note}");
        assert!(!note.contains("SUMMARY"), "only name what is actually over: {note}");
        let both = cap_violation(&LayerSizes { tldr: 4044, summary: 12300, ..Default::default() }).unwrap();
        assert!(both.contains("TLDR") && both.contains("SUMMARY"), "got: {both}");
    }

    #[test]
    fn cap_violation_flags_silently_truncated_context() {
        let note = cap_violation(&LayerSizes { context: 23494, ..Default::default() })
            .expect("23494 > 16000 must be reported");
        assert!(note.contains("CONTEXT") && note.contains("23494") && note.contains("16000"), "got: {note}");
        assert!(note.contains("靜默截斷"), "the report must say the tail is being cut: {note}");
    }

    /// Being over cap has to reach the owner's thread, not just a log line.
    #[test]
    fn the_report_shows_the_over_cap_agents() {
        let mut over = result("小綠隊", true);
        over.cap_note = "TLDR 2044/2000".into();
        let report = build_report(&[over, result("旅遊", false)]);
        assert!(report.contains("⚠ 小綠隊"), "over cap is a problem block: {report}");
        assert!(report.contains("超標：TLDR 2044/2000"), "the number must be in the report: {report}");
        // The problem block comes before the clean roll-up.
        assert!(
            report.find("⚠ 小綠隊").unwrap() < report.find("旅遊").unwrap(),
            "problems sort first: {report}"
        );
        // 旅遊 is clean → it only appears in the roll-up, never near a 超標 line.
        let clean_line = report.lines().find(|l| l.contains("旅遊")).unwrap();
        assert!(!clean_line.contains("超標"), "silent when within limits: {clean_line}");
    }

    /// Call-site guard. The measurement being *correct* is not the point — the
    /// point is that it is *taken*, after the tidy, and that a violation both
    /// reaches the report and counts as a problem.
    ///
    /// A unit test on `cap_violation` alone would have been green throughout
    /// all 26 nights this went unnoticed.
    #[test]
    fn the_nightly_run_actually_weighs_the_result_after_tidying() {
        let src = include_str!("maintenance.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let run_at = body
            .find("async fn run_agent_maintenance(")
            .expect("the per-agent run must exist");
        let run = &body[run_at..];
        let measure_at = run
            .find("measure_layers(&repo)")
            .expect("the nightly run must weigh the layers, not just ask the agent to shrink them");
        let wake_at = run
            .find("wake_if_dirty(")
            .expect("the wake step must exist");
        assert!(
            wake_at < measure_at,
            "measuring before the tidy runs would weigh yesterday's file"
        );
        let after: String = run[measure_at..].chars().take(700).collect();
        assert!(
            after.contains("res.cap_note") && after.contains("res.problem = true"),
            "a violation must reach the report AND mark the agent as a problem, \
             otherwise it is a log line nobody reads:\n{after}"
        );
    }

    /// ② the sinking criteria, ③ rules-before-facts, ④ the backlog.
    #[test]
    fn the_prompt_says_what_to_drop_not_just_how_big_to_be() {
        let p = build_maintenance_prompt("小綠隊", &[], &[]);
        assert!(p.contains("會被程式量"), "it must know the cap is now checked:\n{p}");
        assert!(
            p.contains("只留一行指路") && p.contains("三個月"),
            "a cap with no criteria is why it swapped content instead of shedding it:\n{p}"
        );
        assert!(
            p.contains("保留規則、下沉事實"),
            "rules must outrank facts for the always-loaded layer:\n{p}"
        );
        assert!(
            p.contains("notes-YYYY-MM-DD.md") && p.contains("最舊的"),
            "the 66 unfiled daily notes need clearing oldest-first, rate-limited:\n{p}"
        );
        assert!(
            p.contains("只限「搬」與「併」") && !p.contains(&["不要自己", "大改結構"].concat()),
            "the structure may change tonight, by moving and merging only:\n{p}"
        );
    }

    /// The tidy merges into what exists, may regroup by moving, parks content
    /// instead of deleting it, and says what it changed on a line the report
    /// can quote.
    #[test]
    fn the_prompt_merges_first_and_lets_the_structure_change_tonight() {
        let p = build_maintenance_prompt("tidy-agent", &[], &[]);
        assert!(
            p.contains("先併再寫") && p.contains("只留一份"),
            "today's topics go into the file that already covers them:\n{p}"
        );
        assert!(p.contains("只限「搬」與「併」"), "regrouping is allowed, by moving and merging:\n{p}");
        assert!(
            p.contains("`memory/archive/`") && p.contains("留一行指標"),
            "removed content is parked with a pointer, not deleted:\n{p}"
        );
        assert!(p.contains("就不要動"), "no change for its own sake:\n{p}");
        assert!(
            p.contains(&format!("「{}：」", tidy_metrics::STRUCTURE_LABEL)),
            "the line the report quotes must be asked for by its label:\n{p}"
        );
        assert!(
            p.contains("重複段落數") && p.contains("沒被任何索引提到") && p.contains("淨刪行數"),
            "it must know the three counts are taken by the program:\n{p}"
        );
        assert!(!p.contains("每週一次"), "this is a nightly step now:\n{p}");
    }

    /// The label is read from a tidy turn's reply and from nothing else.
    #[tokio::test]
    async fn the_wake_step_keeps_the_structure_note_of_a_tidy_turn() {
        let d = TurnDispatcher { work: |_| {}, reply: "done\n結構調整：merged x into y" };
        let a = agent_at("note-agent", PathBuf::from("/tmp"));
        let spec = MaintenanceSpec::default();
        let step = wake_if_dirty(&spec, &a, " M TLDR.md\n", &d, &[], None, None, None).await;
        assert!(
            matches!(&step, WakeStep::Dispatched { structure_note: Some(n), .. } if n == "merged x into y"),
            "{step:?}"
        );
        // A turn that was only asked about stray words did no tidy.
        let step = wake_if_dirty(&spec, &a, "", &d, &[], Some("check"), None, None).await;
        assert!(matches!(&step, WakeStep::Dispatched { structure_note: None, .. }), "{step:?}");
    }

    /// Call site: after a tidy turn the run counts what is left and quotes
    /// what the agent said it moved, and both reach the report. A night
    /// without a turn reports neither.
    #[tokio::test]
    async fn the_nightly_run_counts_the_tidy_and_quotes_what_moved() {
        const FACT: &str = "The spare key for the storage room hangs behind the second shelf on the left.";
        fn tidy(repo: &Path) {
            std::fs::remove_file(repo.join("memory/copy.md")).unwrap();
            std::fs::remove_file(repo.join("memory/today.md")).unwrap();
            std::fs::write(repo.join("memory/kept.md"), format!("{FACT}\n")).unwrap();
            git(repo, &["add", "-A"]);
            git(repo, &["commit", "--quiet", "-m", "tidy"]);
        }
        let dir = tempdir().unwrap();
        let repo = dir.path();
        repo_with_a_new_log_line(repo);
        std::fs::write(repo.join("INDEX.md"), "- memory/kept.md\n").unwrap();
        std::fs::write(repo.join("memory/kept.md"), format!("{FACT}\n\nold line\n\nolder line\n")).unwrap();
        std::fs::write(repo.join("memory/copy.md"), format!("{FACT}\n")).unwrap();
        std::fs::write(repo.join("memory/loose.md"), "no index names this file\n").unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "--quiet", "-m", "memory"]);
        // Tonight's new material: a third copy of the same paragraph.
        std::fs::write(repo.join("memory/today.md"), format!("{FACT}\n")).unwrap();

        let d = TurnDispatcher { work: tidy, reply: "整理完成。\n結構調整：把 memory/copy.md 併進 memory/kept.md" };
        let a = agent_at("tidy-agent", repo.to_path_buf());
        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;

        assert!(res.wake_note.contains("已喚醒"), "{res:?}");
        // Counted after the turn: before it there was one duplicate. The
        // copy (1 line) and four lines of kept.md are gone.
        assert_eq!(res.tidy_note, "重複段落 0、沒被索引提到 1 檔、淨刪 5 行", "{res:?}");
        assert_eq!(res.structure_note, "把 memory/copy.md 併進 memory/kept.md", "{res:?}");
        assert!(!res.problem, "the counts are information, not a problem: {res:?}");
        let report = build_report(&[res]);
        assert!(
            report.contains("\n・整理量測：tidy-agent｜重複段落 0、沒被索引提到 1 檔、淨刪 5 行"),
            "{report}"
        );
        assert!(report.contains("\n・結構調整：tidy-agent｜把 memory/copy.md 併進 memory/kept.md"), "{report}");

        let quiet = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;
        assert!(quiet.wake_note.contains(CLEAN_TREE_REASON), "{quiet:?}");
        assert_eq!((quiet.tidy_note.as_str(), quiet.structure_note.as_str()), ("", ""), "{quiet:?}");
    }

    /// An agent with a problem block shows the counts on their own lines.
    #[test]
    fn the_report_shows_the_tidy_counts_in_a_problem_block() {
        let mut flagged = result("tidy-agent", true);
        flagged.tidy_note = "重複段落 2、沒被索引提到 0 檔、淨刪 0 行".into();
        flagged.structure_note = "moved a to b".into();
        let report = build_report(&[flagged, result("other-agent", false)]);
        assert!(report.contains("\n・整理量測：重複段落 2、沒被索引提到 0 檔、淨刪 0 行"), "{report}");
        assert!(report.contains("\n・結構調整：moved a to b"), "{report}");
        assert_eq!(report.matches("整理量測").count(), 1, "nothing for an agent with no tidy turn: {report}");
    }

    /// A skill kage cannot load has to reach the owner's thread, not just a log.
    #[test]
    fn the_report_names_the_misplaced_skill() {
        let mut bad = result("總管", true);
        bad.skill_note = ".claude/skills/course-notes/SKILL.md".into();
        let report = build_report(&[bad, result("旅遊", false)]);
        assert!(report.contains("⚠ 總管"), "a skill that never loads is a problem: {report}");
        assert!(report.contains("skill 位置：.claude/skills/course-notes/SKILL.md"), "name it: {report}");
        assert!(!report.lines().find(|l| l.contains("旅遊")).unwrap().contains("skill 位置"));
    }

    /// Call-site guard: the scan must run, must reach the report, and must wake
    /// the agent — a finding nobody is asked about changes nothing.
    #[test]
    fn the_nightly_run_scans_for_misplaced_skills_and_asks_about_them() {
        let src = include_str!("maintenance.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let run_at = body.find("async fn run_agent_maintenance(").expect("run");
        let run = &body[run_at..];
        let at = run
            .find("skill_audit::find_misplaced(&repo)")
            .expect("the nightly run must scan for skills kage cannot load");
        let after: String = run[at..].chars().take(900).collect();
        assert!(
            after.contains("res.skill_note") && after.contains("res.problem = true"),
            "a finding must reach the report and count as a problem:\n{after}"
        );
        assert!(
            after.contains("skill_audit::wake_prompt") && after.contains("dispatch_ephemeral"),
            "…and the agent has to be asked about it:\n{after}"
        );
    }

    // --- assistant memory mirror -----------------------------------------

    #[tokio::test]
    async fn the_mirror_commits_only_paths_written_during_the_run() {
        let fixture = tempdir().unwrap();
        let src = fixture.path().join("source");
        let repo = fixture.path().join("repo");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(repo.join("ai-auto-memory")).unwrap();
        repo_with_a_new_log_line(&repo);

        let index = "ai-auto-memory/index.md";
        std::fs::write(src.join("index.md"), "entry\n").unwrap();
        std::fs::write(repo.join(index), "entry\n").unwrap();
        std::fs::write(repo.join("ai-auto-memory/review.md"), "shared\n").unwrap();
        git(&repo, &["add", "--", "ai-auto-memory"]);
        git(&repo, &["commit", "--quiet", "-m", "seed mirror"]);

        let unrelated = "ai-auto-memory/unrelated.md";
        std::fs::write(repo.join(unrelated), "staged draft\n").unwrap();
        git(&repo, &["add", "--", unrelated]);
        let staged_before = git(&repo, &["diff", "--cached", "--binary"]);
        let head_before = git(&repo, &["rev-parse", "HEAD"]);

        let agents = [agent_at("mirror-target", repo.clone())];
        let spec = MaintenanceSpec::default();
        let run = || {
            mirror_assistant_memory(&spec, &agents, &NullAudit, Some("mirror-target"), fixture.path(), &src, tonight())
        };

        assert!(run().await.is_none());
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]), head_before);

        std::fs::write(src.join("index.md"), "entry\nsecond entry\n").unwrap();
        std::fs::write(src.join("new.md"), "new memory\n").unwrap();
        std::fs::write(src.join("review.md"), "source edit\n").unwrap();
        std::fs::write(repo.join("ai-auto-memory/review.md"), "destination edit\n").unwrap();
        assert!(run().await.unwrap().1, "the destination edit needs review");
        assert_eq!(git(&repo, &["rev-parse", "HEAD^"]), head_before);
        assert_eq!(
            git(&repo, &["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"]),
            "ai-auto-memory/index.md\nai-auto-memory/new.md"
        );
        assert_eq!(git(&repo, &["diff", "--cached", "--binary"]), staged_before);
        assert_eq!(git(&repo, &["show", "HEAD:ai-auto-memory/index.md"]), "entry\nsecond entry");

        let new_head = git(&repo, &["rev-parse", "HEAD"]);
        assert!(run().await.unwrap().1, "the review remains pending");
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]), new_head);
        assert_eq!(git(&repo, &["diff", "--cached", "--binary"]), staged_before);
    }

    #[tokio::test]
    async fn the_mirror_commits_a_run_that_only_updates_files() {
        let fixture = tempdir().unwrap();
        let src = fixture.path().join("source");
        let repo = fixture.path().join("repo");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(repo.join("ai-auto-memory")).unwrap();
        repo_with_a_new_log_line(&repo);
        let agents = [agent_at("mirror-target", repo.clone())];
        let spec = MaintenanceSpec::default();
        let run = || {
            mirror_assistant_memory(&spec, &agents, &NullAudit, Some("mirror-target"), fixture.path(), &src, tonight())
        };

        std::fs::write(src.join("index.md"), "entry\n").unwrap();
        run().await.unwrap();
        let head_before = git(&repo, &["rev-parse", "HEAD"]);

        std::fs::write(src.join("index.md"), "rewritten entry\n").unwrap();
        let (_, problem) = run().await.unwrap();
        assert!(!problem);
        assert_eq!(git(&repo, &["rev-parse", "HEAD^"]), head_before);
        assert_eq!(
            git(&repo, &["show", "HEAD:ai-auto-memory/index.md"]),
            "rewritten entry"
        );
    }

    #[tokio::test]
    async fn the_mirror_does_not_commit_files_that_look_like_credentials() {
        let fixture = tempdir().unwrap();
        let src = fixture.path().join("source");
        let repo = fixture.path().join("repo");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(repo.join("ai-auto-memory")).unwrap();
        repo_with_a_new_log_line(&repo);
        let head_before = git(&repo, &["rev-parse", "HEAD"]);
        let agents = [agent_at("mirror-target", repo.clone())];
        let spec = MaintenanceSpec::default();

        std::fs::write(src.join("api_token_notes.md"), "where the key lives\n").unwrap();
        let key = ["gh", "p_", &"a".repeat(36)].concat();
        std::fs::write(src.join("setup.md"), format!("use {key}\n")).unwrap();
        std::fs::write(src.join("plain.md"), "ordinary memory\n").unwrap();
        mirror_assistant_memory(&spec, &agents, &NullAudit, Some("mirror-target"), fixture.path(), &src, tonight())
            .await
            .unwrap();

        assert_eq!(git(&repo, &["rev-parse", "HEAD^"]), head_before);
        assert_eq!(
            git(&repo, &["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"]),
            "ai-auto-memory/plain.md"
        );
    }

    #[tokio::test]
    async fn the_mirror_preserves_staged_edits_to_a_path_it_writes() {
        let fixture = tempdir().unwrap();
        let src = fixture.path().join("source");
        let repo = fixture.path().join("repo");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(repo.join("ai-auto-memory")).unwrap();
        repo_with_a_new_log_line(&repo);
        let agents = [agent_at("mirror-target", repo.clone())];
        let spec = MaintenanceSpec::default();
        let run = || {
            mirror_assistant_memory(&spec, &agents, &NullAudit, Some("mirror-target"), fixture.path(), &src, tonight())
        };

        let index = "ai-auto-memory/index.md";
        std::fs::write(src.join("index.md"), "entry\n").unwrap();
        let (_, problem) = run().await.unwrap();
        assert!(!problem);
        assert_eq!(git(&repo, &["show", "HEAD:ai-auto-memory/index.md"]), "entry");

        std::fs::write(repo.join(index), "staged edit\n").unwrap();
        git(&repo, &["add", "--", index]);
        std::fs::write(repo.join(index), "entry\n").unwrap();
        std::fs::write(src.join("index.md"), "rewritten entry\n").unwrap();
        std::fs::write(src.join("new.md"), "new memory\n").unwrap();

        let (note, problem) = run().await.unwrap();
        assert!(problem && note.contains(index), "{note}");
        assert_eq!(git(&repo, &["show", ":ai-auto-memory/index.md"]), "staged edit");
        assert_eq!(
            git(&repo, &["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"]),
            "ai-auto-memory/new.md"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join(index)).unwrap(),
            "rewritten entry\n"
        );
    }

    /// Call-site guard: the mirror must run once per night, and its result must
    /// reach the owner's report.
    #[test]
    fn the_nightly_run_mirrors_the_assistant_memory_and_says_so() {
        let src = include_str!("maintenance.rs");
        let body = src.split(&["#[cfg(", "test)]"].concat()).next().unwrap();
        let entry = ["pub async fn ", "run_maintenance("].concat();
        let run_at = body.find(&entry).expect("nightly entry point");
        let run = body[run_at..]
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let call = ["mirror_assistant_memory(", "spec, agents, audit, main_agent, data_dir, src, now_tw.date_naive()).await"].concat();
        let at = run
            .find(&call)
            .expect("the nightly run must mirror the memory directory");
        // Once per night, so it must sit outside the per-agent loop — after
        // the loop closes, not inside its body.
        let loop_end = run
            .find(&["results.", "push(r);"].concat())
            .expect("the agent loop must still collect results");
        assert!(
            at > loop_end,
            "a mirror inside the loop runs once per agent and races itself"
        );
        let after: String = run[at..].chars().take(600).collect();
        assert!(
            run.contains(&["memory_sync::", "default_source().as_deref()"].concat()),
            "the scheduled run must pass the real source"
        );
        assert!(
            after.contains(&["place_login_line(&mut report, ", "&line, mirror_problem)"].concat()),
            "the mirror note must reach the nightly report:\n{after}"
        );
    }

    #[test]
    fn the_mirror_target_defaults_to_the_main_agent() {
        let spec = MaintenanceSpec::default();
        assert_eq!(spec.mirror_target(Some("Hub")), Some("Hub"));
        // No main agent known and nothing configured: off, never a guess.
        assert_eq!(spec.mirror_target(None), None);
    }

    #[test]
    fn an_explicit_mirror_agent_still_wins() {
        let spec: MaintenanceSpec =
            serde_yaml::from_str("memory_mirror_agent: Kitchen\n").unwrap();
        assert_eq!(spec.mirror_target(Some("Hub")), Some("Kitchen"));
        let off: MaintenanceSpec = serde_yaml::from_str("memory_mirror_agent: ''\n").unwrap();
        assert_eq!(off.mirror_target(Some("Hub")), None);
    }

    #[test]
    fn the_mirror_target_is_named_not_hardcoded() {
        let src = include_str!("maintenance.rs");
        let production = src.split(&["#[cfg(", "test)]"].concat()).next().unwrap();
        let start = production.find(&["async fn ", "mirror_assistant_memory("].concat()).unwrap();
        let end = production[start..].find("\n}\n").unwrap() + start;
        let code: String = production[start..end]
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(code.contains(&["spec.", "mirror_target(main_agent)?"].concat()));
        assert!(code.contains(&["a.handle.", "name == name"].concat()));
        assert!(code.contains(&["repo_files::", "ASSISTANT_MIRROR.path(repo)"].concat()));
    }

    #[test]
    fn should_reset_session_gates_on_safe_distillation() {
        let mut spec = MaintenanceSpec::default();
        // Off by default — never resets regardless of wake outcome.
        assert!(!should_reset_session(&spec, &WakeStep::Dispatched { hold_reason: None, release_reason: None, push_reason: None, structure_note: None }));

        spec.reset_sessions = true;
        // Distilled tonight → safe to reset.
        assert!(should_reset_session(&spec, &WakeStep::Dispatched { hold_reason: None, release_reason: None, push_reason: None, structure_note: None }));
        // Clean tree (nothing new since last distillation) → safe.
        assert!(should_reset_session(&spec, &WakeStep::Skipped(CLEAN_TREE_REASON)));
        // Wake disabled → session may hold undistilled context → keep.
        assert!(!should_reset_session(&spec, &WakeStep::Skipped("wake_agent=false")));
        // Failed distillation → keep.
        assert!(!should_reset_session(&spec, &WakeStep::Failed("boom".into())));
    }

    #[test]
    fn report_block_includes_session_note_only_when_present() {
        // Problem blocks spell out every non-empty field, one per line.
        let mut bad = result("財務", true);
        bad.reset_note = "已重置".into();
        let report = build_report(&[bad, result("旅遊", false)]);
        assert!(report.contains("・session：已重置"), "{report}");
        // Clean agents are rolled up — no per-field detail, so no session line
        // may leak from them.
        let clean = build_report(&[result("旅遊", false)]);
        assert!(!clean.contains("session"), "{clean}");
    }

    #[test]
    fn report_puts_problems_first_with_warning() {
        let results = vec![
            result("財務", false),
            result("旅遊", true),
            result("健康", false),
        ];
        let report = build_report(&results);
        let lines: Vec<&str> = report.lines().collect();
        // Headline carries the counts so the phone preview already tells the story.
        assert_eq!(lines[0], "🌙 夜間記憶維護完成：2 正常．1 問題");
        // The problem block comes before the clean roll-up, marked ⚠.
        assert!(
            report.find("⚠ 旅遊").expect("problem block") < report.find("✅ 正常").expect("roll-up"),
            "problem sorts first: {report}"
        );
        // Clean agents are grouped into one line, not one block each.
        assert!(report.contains("・未喚醒（無未提交變更）：財務、健康"), "{report}");
        assert!(!report.contains("⚠ 財務"));
    }

    #[test]
    fn problem_block_puts_each_field_on_its_own_line() {
        let mut bad = result("Jobs", true);
        bad.wake_note = "喚醒失敗——OpenAI 額度已用完（12:25 PM 恢復）".into();
        let report = build_report(&[bad]);
        assert!(!report.contains('｜'), "no fullwidth-pipe row format anywhere: {report}");
        assert!(!report.contains("喚醒["), "no bracketed field format: {report}");
        let block: Vec<&str> = report.lines().skip_while(|l| !l.starts_with("⚠ Jobs")).collect();
        assert!(block[0] == "⚠ Jobs", "agent name stands alone on its line: {report}");
        assert!(
            block.iter().any(|l| l.starts_with("・喚醒：")),
            "each field starts its own line: {report}"
        );
    }

    #[test]
    fn report_empty_results_message() {
        let report = build_report(&[]);
        assert!(report.contains("沒有符合條件"));
    }

    // --- vendor-error humanizing --------------------------------------------

    #[test]
    fn quota_error_openai_is_humanized_with_reset_time() {
        let raw = "codex exited with 1: OpenAI Codex v0.153.4\n--------\nworkdir: /x\nmodel: gpt-6-astra\n--------\nERROR: You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/codex/settings/usage to purchase more credits or try again at 12:25 PM.\ntokens used\n2,660,298";
        assert_eq!(
            humanize_dispatch_error(raw).as_deref(),
            Some("OpenAI 額度已用完（12:25 PM 恢復）")
        );
    }

    #[test]
    fn quota_error_claude_is_humanized_in_taipei_time() {
        // epoch 0 = 1970-01-01 08:00 Taipei — a wrong/missing +8 conversion
        // would render 00:00 and fail here.
        let raw = "Claude AI usage limit reached|0";
        assert_eq!(
            humanize_dispatch_error(raw).as_deref(),
            Some("Claude 額度已用完（01/01 08:00 恢復）")
        );
    }

    #[test]
    fn unknown_dispatch_error_is_not_humanized() {
        assert_eq!(humanize_dispatch_error("segfault in codex"), None);
        // The report line then falls back to the truncated raw dump — that
        // path lives at the WakeStep::Failed call site, guarded below.
    }

    /// Call-site guard: the humanizer must run where the wake failure becomes
    /// a report line. A unit test on `humanize_dispatch_error` alone stays
    /// green if the call site keeps dumping `truncate(e, 500)` — which is the
    /// exact regression this exists to block.
    #[test]
    fn wake_failure_report_line_uses_the_humanizer() {
        let src = include_str!("maintenance.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let failed_at = body
            .find("WakeStep::Failed(e) =>")
            .expect("the wake-failed arm must exist");
        let arm: String = body[failed_at..].chars().take(700).collect();
        assert!(
            arm.contains("humanize_dispatch_error(e)"),
            "the failed arm must try the humanizer before dumping raw text:\n{arm}"
        );
        assert!(
            arm.contains("truncate(e,"),
            "unknown shapes must still fall back to a truncated dump:\n{arm}"
        );
    }

    // --- agent selection ---------------------------------------------------

    #[test]
    fn select_agents_empty_means_all() {
        let all = vec![
            agent_at("財務", PathBuf::from("/a")),
            agent_at("旅遊", PathBuf::from("/b")),
        ];
        let spec = MaintenanceSpec::default();
        assert_eq!(select_agents(&spec, &all).len(), 2);
    }

    #[test]
    fn select_agents_filters_by_name() {
        let all = vec![
            agent_at("財務", PathBuf::from("/a")),
            agent_at("旅遊", PathBuf::from("/b")),
            agent_at("健康", PathBuf::from("/c")),
        ];
        let mut spec = MaintenanceSpec::default();
        spec.agents = vec!["旅遊".into(), "健康".into()];
        let sel = select_agents(&spec, &all);
        assert_eq!(sel.len(), 2);
        assert_eq!(sel[0].handle.name, "旅遊");
        assert_eq!(sel[1].handle.name, "健康");
    }

    #[test]
    fn parse_auth_status_reads_logged_in_and_plan() {
        let legacy = r#"{"loggedIn": true, "authMethod": "claude.ai", "subscriptionType": "max",
                         "expiresAt": "2026-12-20T16:12:00Z"}"#;
        let ok = parse_auth_status(legacy).unwrap();
        assert_eq!(ok.logged_in, Some(true));
        assert_eq!(ok.subscription, "max");
        assert_eq!(ok.login_expires_at, None);

        let dead = parse_auth_status(r#"{"loggedIn": false}"#).unwrap();
        assert_eq!(dead.logged_in, Some(false));
        assert!(dead.subscription.is_empty());
        assert_eq!(dead.login_expires_at, None);
        assert!(parse_auth_status("not json at all").is_err());
        assert!(parse_auth_status(r#"{"subscriptionType": "max"}"#).is_err());
    }

    #[test]
    fn parse_auth_status_reads_only_a_valid_login_deadline() {
        let valid = r#"{"loggedIn": true, "loginExpiresAt": "2026-12-20T16:12:00Z"}"#;
        assert_eq!(
            parse_auth_status(valid).unwrap().login_expires_at,
            Some("2026-12-20T16:12:00Z".parse().unwrap())
        );
        for bad in [
            serde_json::json!("invalid"),
            serde_json::json!(123),
            serde_json::Value::Null,
        ] {
            let status = serde_json::json!({
                "loggedIn": true,
                "subscriptionType": "max",
                "loginExpiresAt": bad,
            });
            let probe = parse_auth_status(&status.to_string()).unwrap();
            assert_eq!(probe.logged_in, Some(true));
            assert_eq!(probe.subscription, "max");
            assert_eq!(probe.login_expires_at, None);
        }
    }

    #[test]
    fn login_status_warns_three_days_before_the_earliest_end_and_treats_elapsed_as_logged_out() {
        let expires_at: DateTime<Utc> = "2026-12-20T16:12:00Z".parse().unwrap();
        let probe = LoginProbe {
            logged_in: Some(true),
            login_expires_at: Some(expires_at),
            ..Default::default()
        };
        assert_eq!(
            login_status(&probe, expires_at - TimeDelta::days(6) - TimeDelta::seconds(1)),
            LoginStatus::Healthy
        );
        for remaining in [TimeDelta::days(6), TimeDelta::days(3), TimeDelta::hours(1)] {
            assert_eq!(
                login_status(&probe, expires_at - remaining),
                LoginStatus::Expiring(expires_at, remaining),
                "{remaining}: warn from three days before the earliest possible end"
            );
        }
        for now in [expires_at, expires_at + TimeDelta::seconds(1)] {
            assert_eq!(login_status(&probe, now), LoginStatus::LoggedOut);
        }
        let logged_out = LoginProbe {
            logged_in: Some(false),
            ..probe
        };
        assert_eq!(
            login_status(&logged_out, expires_at - TimeDelta::days(3)),
            LoginStatus::LoggedOut
        );
    }

    #[test]
    fn login_line_shows_the_local_expiry_date_time_and_weekday() {
        let expires_at = "2026-12-20T16:12:00Z".parse().unwrap();
        let line = login_line(
            &LoginProbe::default(),
            LoginStatus::Expiring(expires_at, TimeDelta::days(5)),
        );
        assert!(
            line.starts_with("🔑 Claude 登入將在 12/18（五）00:12～12/21（一）00:12 之間到期（最早還有 2 天）"),
            "{line}"
        );
        let line = login_line(
            &LoginProbe::default(),
            LoginStatus::Expiring(expires_at, TimeDelta::hours(1)),
        );
        assert!(
            line.starts_with("🔑 Claude 登入將在 12/21（一）00:12 前隨時到期（最晚還有 1 小時）"),
            "{line}"
        );
        assert!(
            line.contains("到期後所有回合會失敗") && line.contains("/modelauth"),
            "{line}"
        );
    }

    #[test]
    fn login_line_says_what_to_press_when_logged_out() {
        let dead = LoginProbe {
            logged_in: Some(false),
            claude_version: "2.1.270 (Claude Code)".into(),
            codex_version: "codex-cli 0.160.0".into(),
            ..Default::default()
        };
        let line = login_line(&dead, LoginStatus::LoggedOut);
        assert!(line.starts_with("🔴") && line.contains("/modelauth"), "got: {line}");
        assert!(line.contains("2.1.270"), "版本要跟著報，靜默升級才看得見");

        let ok = LoginProbe {
            logged_in: Some(true),
            subscription: "max".into(),
            ..Default::default()
        };
        let line = login_line(&ok, LoginStatus::Healthy);
        assert!(
            line.contains("登入正常") && line.contains("max") && !line.contains("/modelauth"),
            "got: {line}"
        );

        let unknown = LoginProbe {
            logged_in: None,
            detail: "claude auth status 逾時（20s）".into(),
            ..Default::default()
        };
        assert!(
            login_line(&unknown, LoginStatus::Unknown).contains("逾時"),
            "讀不到要說為什麼讀不到"
        );
    }

    #[test]
    fn a_dead_login_goes_to_the_top_of_the_report() {
        let mut r = "🌙 夜間記憶維護完成：9 正常".to_string();
        place_login_line(&mut r, "🔴 dead", true);
        assert!(r.starts_with("🔴 dead"), "got: {r}");
        assert!(r.contains("🌙 夜間記憶維護完成"), "原報告不能丟");

        let mut r = "🌙 夜間記憶維護完成：9 正常".to_string();
        place_login_line(&mut r, "🔑 ok", false);
        assert!(r.starts_with("🌙") && r.ends_with("🔑 ok"), "got: {r}");
    }

    fn fake_claude(dir: &Path, auth_status: &serde_json::Value) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let fake = dir.join("claude");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo '9.9.9 (fake)'; exit 0; fi\n\
                 cat <<'JSON'\n{auth_status}\nJSON\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A process another test forks while the script is open for writing
        // keeps it busy until that process has started its own program.
        while std::process::Command::new(&fake)
            .arg("--version")
            .output()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::ExecutableFileBusy)
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        fake
    }

    /// The probe reads a logged-out status and survives a missing Codex binary.
    #[tokio::test]
    async fn the_probe_reads_a_real_auth_status_shape() {
        let dir = tempdir().unwrap();
        let fake = fake_claude(dir.path(), &serde_json::json!({
            "loggedIn": false,
            "authMethod": "claude.ai",
        }));
        let p = probe_claude_login(fake.to_str().unwrap(), "/nonexistent/codex-bin").await;
        assert_eq!(p.logged_in, Some(false));
        assert_eq!(p.claude_version, "9.9.9 (fake)");
        assert!(
            p.codex_version.starts_with('?'),
            "codex 不存在不能讓探測崩潰，要標記：{}",
            p.codex_version
        );
    }

    async fn nightly_reports_with_login(
        expires_at: DateTime<Utc>,
        report: ReportMode,
        disk_warn_free_gib: u64,
    ) -> Vec<String> {
        let dir = tempdir().unwrap();
        let fake = fake_claude(dir.path(), &serde_json::json!({
            "loggedIn": true,
            "subscriptionType": "max",
            "loginExpiresAt": expires_at.to_rfc3339(),
        }));
        let spec = MaintenanceSpec {
            disk_cleanup: false,
            disk_warn_free_gib: Some(disk_warn_free_gib),
            report,
            ..Default::default()
        };
        let mut sent = Vec::new();
        run_maintenance_with(
            &spec,
            &[],
            &crate::bot::dispatcher::MockDispatcher::returning("unused"),
            &NullAudit,
            None,
            dir.path(),
            None,
            probe_claude_login(fake.to_str().unwrap(), "/nonexistent/codex-bin"),
            |report| {
                sent.push(report);
                std::future::ready(true)
            },
        )
        .await;
        sent
    }

    #[tokio::test]
    async fn nightly_reports_send_an_expiring_login_at_the_top() {
        let expires_at = Utc::now() + TimeDelta::hours(1);
        let sent = nightly_reports_with_login(expires_at, ReportMode::OnProblem, 0).await;
        assert_eq!(sent.len(), 1, "expiring login alone must send the report");
        assert!(
            sent[0].starts_with("🔑 Claude 登入將在") && sent[0].contains("/modelauth"),
            "the first line must be the expiry warning: {}",
            sent[0]
        );
        let before_earliest_end = nightly_reports_with_login(
            Utc::now() + TimeDelta::days(5),
            ReportMode::OnProblem,
            0,
        )
        .await;
        assert_eq!(
            before_earliest_end.len(),
            1,
            "the sign-in can end three days before loginExpiresAt, so five days out must warn"
        );
        assert!(before_earliest_end[0].starts_with("🔑 Claude 登入將在"));
        let with_disk_warning =
            nightly_reports_with_login(expires_at, ReportMode::OnProblem, u64::MAX).await;
        assert_eq!(with_disk_warning.len(), 1);
        assert!(
            with_disk_warning[0].starts_with("🔑 Claude 登入將在")
                && with_disk_warning[0].contains("低於警告門檻"),
            "the expiry warning must stay above the disk warning: {}",
            with_disk_warning[0]
        );
    }

    #[tokio::test]
    async fn nightly_reports_skip_a_healthy_login_in_on_problem_mode() {
        let expires_at = Utc::now() + TimeDelta::days(7);
        let sent = nightly_reports_with_login(expires_at, ReportMode::OnProblem, 0).await;
        assert!(
            sent.is_empty(),
            "a healthy login must keep quiet nights quiet: {sent:?}"
        );
        let always = nightly_reports_with_login(expires_at, ReportMode::Always, 0).await;
        assert_eq!(always.len(), 1);
        let date = |t: DateTime<Utc>| t.with_timezone(&taipei_offset()).format("%m/%d");
        let range = format!("{}～{}", date(expires_at - TimeDelta::days(3)), date(expires_at));
        assert!(
            always[0].contains(&format!("登入正常（max）｜到期 {range}")),
            "a healthy login line must include its local expiry date: {}",
            always[0]
        );
    }

    #[tokio::test]
    async fn nightly_reports_send_one_red_line_for_an_elapsed_login() {
        let expires_at = Utc::now() - TimeDelta::hours(1);
        let sent = nightly_reports_with_login(expires_at, ReportMode::OnProblem, 0).await;
        assert_eq!(
            sent.len(),
            1,
            "elapsed login must send even when loggedIn is true"
        );
        assert!(
            sent[0].starts_with("🔴"),
            "a passed deadline must use the logged-out line"
        );
        assert_eq!(
            sent[0].matches("/modelauth").count(),
            1,
            "only one login warning"
        );
    }

    #[test]
    fn the_nightly_run_probes_login_and_places_the_line() {
        let src = include_str!("maintenance.rs");
        let body = src.split(&["#[cfg(", "test)]"].concat()).next().unwrap();
        let code = body.lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let (_, night) = code
            .split_once(&["pub async fn run_", "maintenance("].concat())
            .expect("nightly maintenance entry");
        let (entry, arm) = night
            .split_once(&["async fn run_maintenance", "_with"].concat())
            .expect("nightly report path");
        assert!(entry.contains(&["probe_claude_login(&claude_bin, &codex_bin)", ".await"].concat()));
        assert!(entry.contains(&["run_maintenance", "_with("].concat()));
        assert!(entry.contains(&["probe_login,\n", "        |report: String| async move {"].concat()));
        assert!(entry.contains(&["sender.send_single(target, ", "&report)"].concat()));
        let build = arm.find("build_report(&results)").expect("report is built");
        let probe = arm
            .find(&["probe_login", ".await"].concat())
            .expect("夜維護必須探測 claude 登入狀態");
        let place = arm
            .find(&["place_login_line(&mut report, ", "&login"].concat())
            .expect("探測結果必須進報告");
        let send = arm
            .find(&["send_report(report)", ".await"].concat())
            .expect("report is sent");
        assert!(
            build < probe && probe < place && place < send,
            "登入那行要在報告組好之後、送出之前放進去"
        );
    }

    #[test]
    fn the_nightly_send_gate_uses_the_probed_login_deadline() {
        let src = include_str!("maintenance.rs");
        let body = src.split(&["#[cfg(", "test)]"].concat()).next().unwrap();
        let (_, run) = body
            .split_once(&["async fn run_maintenance", "_with"].concat())
            .expect("nightly maintenance report path");
        let code = run
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let gate = code
            .find(&["if !should_send_", "report(spec.report, &signals)"].concat())
            .expect("nightly report skip gate");
        let before_gate = &code[..gate];
        assert!(
            before_gate.contains(&["let login_status = ", "login_status(&probe, Utc::now());"].concat()),
            "the skip gate must use the current status of the login probe"
        );
        assert!(
            before_gate.contains(&[
                "let login_expiring = ",
                "matches!(login_status, LoginStatus::Expiring(_, _));",
            ].concat()),
            "the skip gate must account for an expiring login"
        );
    }

    /// Call-site guard: the free-space check exists only if the nightly run
    /// calls it after the login line and before the report is sent.
    #[test]
    fn the_nightly_run_checks_free_space_before_sending() {
        let src = include_str!("maintenance.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let run = body
            .find(&["async fn run_maintenance", "_with"].concat())
            .expect("nightly report path");
        // Comment lines are dropped so a commented-out call cannot pass.
        let arm: String = body[run..]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let arm = arm.as_str();
        let login = arm
            .find(&["place_login_line(&mut report, &login", ", logged_out)"].concat())
            .expect("login line placed");
        let space = arm
            .find(&["free_", "space("].concat())
            .expect("夜維護必須檢查剩餘空間");
        let warn = arm
            .find(&["low_space_", "line("].concat())
            .expect("低空間警告必須進報告");
        let send = arm
            .find(&["send_report(report)", ".await"].concat())
            .expect("report is sent");
        let top = arm
            .find(&["place_login_line(&mut report, &line, ", "true)"].concat())
            .expect("低空間警告要放在報告前面");
        assert!(
            login < space && space < warn && warn < top && top < send,
            "空間檢查要在一般登入狀態之後執行，並在送出前將低空間警告置於前段"
        );
        let call = &arm[warn..warn + arm[warn..].find(';').expect("call ends")];
        assert!(
            call.contains(&["spec.disk_warn", "_free_gib"].concat()),
            "the configured threshold must reach the warning:\n{call}"
        );
    }

    #[test]
    fn disk_warn_free_gib_defaults_to_none_and_zero_is_explicit() {
        let d: MaintenanceSpec = serde_yaml::from_str("{}").unwrap();
        assert_eq!(d.disk_warn_free_gib, None);
        let z: MaintenanceSpec = serde_yaml::from_str("disk_warn_free_gib: 0").unwrap();
        assert_eq!(z.disk_warn_free_gib, Some(0));
    }

    #[test]
    fn report_mode_defaults_to_always_and_parses_on_problem() {
        assert_eq!(MaintenanceSpec::default().report, ReportMode::Always);
        let d: MaintenanceSpec = serde_yaml::from_str("{}").unwrap();
        assert_eq!(d.report, ReportMode::Always);
        let p: MaintenanceSpec = serde_yaml::from_str("report: on_problem").unwrap();
        assert_eq!(p.report, ReportMode::OnProblem);
    }

    #[test]
    fn always_mode_sends_even_on_a_quiet_night() {
        assert!(should_send_report(ReportMode::Always, &NightlySignals::default()));
    }

    #[test]
    fn on_problem_mode_is_quiet_when_nothing_is_wrong() {
        assert!(!should_send_report(ReportMode::OnProblem, &NightlySignals::default()));
    }

    #[test]
    fn on_problem_mode_sends_for_each_problem() {
        let d = NightlySignals::default();
        let cases = [
            ("agent_problem", NightlySignals { agent_problem: true, ..d }),
            ("mirror_problem", NightlySignals { mirror_problem: true, ..d }),
            ("cleanup_failed", NightlySignals { cleanup_failed: true, ..d }),
            ("logged_out", NightlySignals { logged_out: true, ..d }),
            ("login_expiring", NightlySignals { login_expiring: true, ..d }),
            ("low_space", NightlySignals { low_space: true, ..d }),
            ("space_unreadable", NightlySignals { space_unreadable: true, ..d }),
        ];
        for (name, signals) in cases {
            assert!(
                should_send_report(ReportMode::OnProblem, &signals),
                "{name} alone must make the report worth sending"
            );
        }
    }

    /// Call-site guard: a cleanup that ran but left entries it set out to
    /// remove is a failed cleanup, so `report: on_problem` still sends and the
    /// audit row is not marked ok.
    #[test]
    fn leftover_cleanup_entries_make_the_night_a_problem() {
        let src = include_str!("maintenance.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let at = body
            .find(&["Ok(clean", "up) =>"].concat())
            .expect("cleanup Ok arm");
        let end = body[at..].find("Err(detail)").expect("Err arm follows") + at;
        let arm: String = body[at..end]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            arm.contains(&["cleanup_failed = cleanup", ".failed() > 0;"].concat()),
            "leftovers must set cleanup_failed:\n{arm}"
        );
        assert!(
            arm.contains(&["\"disk_cleanup\", ", "!cleanup_failed,"].concat()),
            "the audit row must not say ok when something was left:\n{arm}"
        );
    }

    /// Call-site guard: the gate exists only if the nightly run asks it before
    /// sending, returns early when it says no, and fills every signal from a
    /// real value.
    #[test]
    fn nightly_send_is_gated_by_report_mode() {
        let src = include_str!("maintenance.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let run = body
            .find(&["async fn run_maintenance", "_with"].concat())
            .expect("nightly report path");
        // Comment lines are dropped so a commented-out gate cannot pass.
        let arm: String = body[run..]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let arm = arm.as_str();
        let gate = arm
            .find(&["if !should_send_", "report(spec.report"].concat())
            .expect("the nightly send must consult the report mode");
        let send = arm
            .find(&["send_report(report)", ".await"].concat())
            .expect("report is sent");
        assert!(gate < send, "the gate must come before the send");
        assert!(
            arm[gate..send]
                .lines()
                .map(str::trim)
                .any(|l| l == ["return ", "!signals.any();"].concat()),
            "a skipped night must return before sending (a commented-out return does not count)"
        );
        let lit_at = arm
            .find(&["NightlySignals", " {"].concat())
            .expect("signals literal in the nightly run");
        let lit_end = arm[lit_at..].find('}').expect("literal closes") + lit_at;
        let lit = &arm[lit_at..lit_end];
        assert!(
            !lit.contains(&[": fal", "se"].concat()),
            "signals must come from real values:\n{lit}"
        );
        // Each field must come from the local of the same name: a field fed
        // by another signal (`low_space: logged_out`) keeps every name present
        // and would still pass a bare name check.
        let lines: Vec<&str> = lit.lines().map(str::trim).collect();
        for field in [
            "mirror_problem",
            "cleanup_failed",
            "logged_out",
            "login_expiring",
            "low_space",
            "space_unreadable",
        ] {
            let shorthand = format!("{field},");
            assert!(
                lines.contains(&shorthand.as_str()),
                "{field} must be set from the local of the same name:\n{lit}"
            );
        }
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with(&["agent_problem: results", ".iter()"].concat())),
            "agent_problem must come from the agent results:\n{lit}"
        );
    }

    // --- kage's own files and the agent's leftovers ------------------------
    //
    // The bug these guard: kage's notice queue sat tracked in a few repos;
    // reading it deletes it, so the tree was dirty every night and the agent
    // was woken every night for a file it never wrote. The nightly report
    // never said which file, and nothing committed it after the turn.

    /// Dispatcher standing in for the agent's nightly turn: writes `files`
    /// into the repo and commits nothing.
    struct WritingDispatcher {
        repo: PathBuf,
        files: Vec<(&'static str, Vec<u8>)>,
        calls: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl AgentDispatcher for WritingDispatcher {
        async fn dispatch(
            &self,
            _a: &LoadedAgent,
            _r: &str,
            _t: &str,
        ) -> Result<AgentResponse, DispatchError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            for (rel, body) in &self.files {
                let p = self.repo.join(rel);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, body).unwrap();
            }
            Ok(AgentResponse::text_only("done"))
        }
    }

    #[derive(Default)]
    struct VecAudit(std::sync::Mutex<Vec<serde_json::Value>>);
    impl AuditSink for VecAudit {
        fn append(&self, event: &AuditEvent) -> std::io::Result<()> {
            self.0.lock().unwrap().push(event.data.clone());
            Ok(())
        }
    }
    impl VecAudit {
        fn action(&self, action: &str) -> Option<serde_json::Value> {
            self.0.lock().unwrap().iter().find(|d| d["action"] == action).cloned()
        }
    }

    const SEARCHABLE: &str = "The tide table hangs by the harbour office door and is replaced every month.";

    fn repo_with_a_note(dir: &Path) {
        repo_with_a_new_log_line(dir);
        std::fs::write(dir.join("memory/harbour.md"), format!("# Harbour\n\n{SEARCHABLE}\n")).unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "--quiet", "-m", "notes"]);
    }

    #[tokio::test]
    async fn the_nightly_run_stores_the_repository_passages_for_the_search_command() {
        let dir = tempdir().unwrap();
        repo_with_a_note(dir.path());
        let data = tempdir().unwrap();
        let audit = VecAudit::default();
        let a = agent_at("search-agent", dir.path().to_path_buf());

        let res =
            run_agent_maintenance(&quiet_spec(), &a, &CountingDispatcher::new(), &audit, now_tw(), data.path()).await;

        assert_eq!(res.search_note, "", "{res:?}");
        assert!(!res.problem, "{res:?}");
        let index = crate::memsearch::store::index_dir(data.path(), "search-agent");
        let stored = crate::memsearch::store::load(&index).expect("the passage store is written");
        let note = stored.files.iter().find(|f| f.rel == "memory/harbour.md").expect("the note is indexed");
        assert_eq!(note.passages.len(), 1);
        assert_eq!(note.passages[0].text, SEARCHABLE);
        assert_eq!(stored.built, now_tw().format("%Y-%m-%d %H:%M").to_string());
        let event = audit.action("search_index").expect("audited");
        assert_eq!(event["detail"]["resplit"], stored.files.len());
        assert_eq!(git(dir.path(), &["status", "--porcelain"]), "", "nothing is written into the repository");
    }

    #[tokio::test]
    async fn a_failed_search_index_is_one_line_and_the_rest_of_the_night_still_runs() {
        let dir = tempdir().unwrap();
        repo_with_a_note(dir.path());
        let data = tempdir().unwrap();
        // The index root cannot be created: a file is in the way.
        std::fs::write(data.path().join(crate::memsearch::store::INDEX_ROOT), "in the way").unwrap();
        let audit = VecAudit::default();
        let a = agent_at("search-agent", dir.path().to_path_buf());
        let mut spec = quiet_spec();
        spec.reset_sessions = true;

        let res = run_agent_maintenance(&spec, &a, &CountingDispatcher::new(), &audit, now_tw(), data.path()).await;

        assert!(res.search_note.contains("沒有更新"), "{res:?}");
        assert!(res.problem, "a stale index is reported: {res:?}");
        assert!(build_report(std::slice::from_ref(&res)).contains("搜尋索引"), "the line reaches the report");
        let failed = audit.action("search_index").expect("audited");
        assert!(failed["detail"]["error"].is_string(), "{failed}");
        // The steps after it ran: the layers were weighed and the session
        // step was reached.
        assert!(audit.action("layer_caps").is_some(), "the night stopped at the index: {res:?}");
        assert_ne!(res.reset_note, "", "{res:?}");
    }

    #[test]
    fn an_index_with_unreadable_files_is_reported() {
        let mut stats = crate::memsearch::store::ScanStats::default();
        assert_eq!(search_index_note(&stats), None);
        stats.unreadable = 2;
        assert!(search_index_note(&stats).unwrap().contains("2 個檔讀不到"));
        // And the nightly run puts that line in the result.
        let src = include_str!("maintenance.rs");
        let production = &src[..src.find("#[cfg(test)]").expect("test module")];
        let call = ["if let Some(note) = search_index_note(", "&stats) {\n                    res.search_note = note;\n                    res.problem = true;"].concat();
        assert!(production.contains(&call), "the nightly run no longer reports an incomplete index");
    }

    #[test]
    fn the_search_index_is_refreshed_after_leftovers_are_committed() {
        let src = include_str!("maintenance.rs");
        let production = &src[..src.find("#[cfg(test)]").expect("test module")];
        let body = &production[production.find("async fn run_agent_maintenance(").expect("run")..];
        let body = &body[..body.find("\n}\n").expect("end of run")];
        let committed = body.find(&["commit_leftovers(", "&repo, &after)"].concat()).expect("leftovers are committed");
        let refreshed = body.find(&["refresh_search_index(", "data_dir, &name, &repo, now_tw)"].concat()).expect("the index is refreshed in the nightly run");
        assert!(refreshed > committed, "the index must see the files as they stand after the turn");
    }

    fn tracked_notice_queue(dir: &Path) {
        repo_with_a_new_log_line(dir);
        std::fs::create_dir_all(dir.join("memory/briefs")).unwrap();
        std::fs::write(dir.join("memory/briefs/.pending-notices"), "old notice\n").unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "--quiet", "-m", "agent committed everything"]);
    }

    #[tokio::test]
    async fn a_tracked_notice_queue_is_untracked_and_wakes_nobody() {
        let dir = tempdir().unwrap();
        tracked_notice_queue(dir.path());
        // Read and cleared by the agent's last turn.
        std::fs::remove_file(dir.path().join("memory/briefs/.pending-notices")).unwrap();
        let d = CountingDispatcher::new();
        let a = agent_at("notice-agent", dir.path().to_path_buf());

        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;

        assert_eq!(d.count(), 0, "kage's own queue is not new material: {res:?}");
        assert!(!res.problem, "{res:?}");
        assert_eq!(git(dir.path(), &["ls-files", "memory/briefs/.pending-notices"]), "");
        assert_eq!(git(dir.path(), &["status", "--porcelain"]), "");
        let exclude = std::fs::read_to_string(dir.path().join(".git/info/exclude")).unwrap();
        assert!(exclude.lines().any(|l| l == "/memory/briefs/.pending-notices"), "{exclude}");

        // A new notice written tomorrow no longer shows up at all.
        std::fs::write(dir.path().join("memory/briefs/.pending-notices"), "new\n").unwrap();
        assert_eq!(git(dir.path(), &["status", "--porcelain"]), "");
    }

    /// The untracking commit records only the removal: the notice still
    /// waiting to be read stays on disk, and what the agent staged stays staged.
    #[tokio::test]
    async fn untracking_keeps_the_waiting_notice_and_the_agents_staging() {
        let dir = tempdir().unwrap();
        tracked_notice_queue(dir.path());
        std::fs::write(dir.path().join("memory/briefs/.pending-notices"), "old notice\nunread\n").unwrap();
        std::fs::write(dir.path().join("SUMMARY.md"), "staged by the agent\n").unwrap();
        git(dir.path(), &["add", "SUMMARY.md"]);

        let staged_before = git(dir.path(), &["diff", "--cached", "--name-only"]);
        let untracked = keep_scratch_out_of_git(dir.path()).await.unwrap();

        assert_eq!(untracked, vec!["memory/briefs/.pending-notices".to_string()]);
        assert_eq!(
            git(dir.path(), &["show", "--name-status", "--format=%s", "HEAD"]),
            "chore(kage): 不追蹤 kage 的暫存檔\n\nD\tmemory/briefs/.pending-notices"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("memory/briefs/.pending-notices")).unwrap(),
            "old notice\nunread\n"
        );
        assert_eq!(git(dir.path(), &["diff", "--cached", "--name-only"]), staged_before);
        // Idempotent: the second night finds nothing to do and adds no lines.
        let exclude = std::fs::read_to_string(dir.path().join(".git/info/exclude")).unwrap();
        assert!(keep_scratch_out_of_git(dir.path()).await.unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(dir.path().join(".git/info/exclude")).unwrap(), exclude);
    }

    /// kage's other records (a pipeline stage brief) are committed by kage
    /// before the check, not counted as the agent's material.
    #[tokio::test]
    async fn kage_written_briefs_are_committed_by_kage_and_wake_nobody() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        let brief = dir.path().join("memory/briefs/2026-11-29/0830-x-stage1.md");
        std::fs::create_dir_all(brief.parent().unwrap()).unwrap();
        std::fs::write(&brief, "stage one\n").unwrap();
        let d = CountingDispatcher::new();
        let a = agent_at("brief-agent", dir.path().to_path_buf());

        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;

        assert_eq!(d.count(), 0, "{res:?}");
        assert_eq!(git(dir.path(), &["status", "--porcelain"]), "");
        assert!(git(dir.path(), &["show", "--name-only", "--format=", "HEAD"]).contains("0830-x-stage1.md"));
    }

    /// After the turn, what the agent left uncommitted is committed for it,
    /// and both the wake reason and the commit name the files.
    #[tokio::test]
    async fn leftovers_after_the_turn_are_committed_and_named() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::write(dir.path().join("memory/notes-2026-11-28.md"), "filed\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "--quiet", "-m", "yesterday's note"]);
        // The agent filed yesterday's note away and deleted it.
        std::fs::remove_file(dir.path().join("memory/notes-2026-11-28.md")).unwrap();
        std::fs::write(dir.path().join("TLDR.md"), "changed today\n").unwrap();
        let d = WritingDispatcher {
            repo: dir.path().to_path_buf(),
            files: vec![("memory/筆記-11-29.md", b"filed tonight\n".to_vec())],
            calls: AtomicUsize::new(0),
        };
        let audit = VecAudit::default();
        let a = agent_at("leftover-agent", dir.path().to_path_buf());

        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &audit, now_tw()).await;

        assert_eq!(d.calls.load(Ordering::SeqCst), 1);
        assert!(res.wake_note.contains("TLDR.md"), "{res:?}");
        assert_eq!(git(dir.path(), &["status", "--porcelain"]), "", "nothing left behind");
        assert_eq!(
            git(dir.path(), &["log", "-1", "--format=%s"]),
            "chore(kage): 代提交夜間整理後仍未提交的檔"
        );
        let files = git(dir.path(), &["-c", "core.quotepath=false", "show", "--name-only", "--format=", "HEAD"]);
        assert!(
            files.contains("TLDR.md")
                && files.contains("memory/筆記-11-29.md")
                && files.contains("memory/notes-2026-11-28.md"),
            "the deletion is committed too: {files}"
        );
        assert!(res.leftover_note.contains("代提交 3 個"), "{res:?}");
        assert!(!res.problem, "{res:?}");
        let wake = audit.action("wake_agent").expect("wake audited");
        assert_eq!(
            wake["detail"]["reasons"],
            serde_json::json!(["memory/notes-2026-11-28.md", "TLDR.md"])
        );
        let left = audit.action("commit_leftovers").expect("leftovers audited");
        assert_eq!(left["detail"]["committed_count"], 3);
    }

    /// A credential-looking leftover is not committed; it is reported once,
    /// and while it stays unchanged it wakes nobody on later nights.
    #[tokio::test]
    async fn a_secret_looking_leftover_is_reported_once_and_wakes_nobody_after() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::write(dir.path().join(".env"), "API=1\n").unwrap();
        let d = CountingDispatcher::new();
        let a = agent_at("secret-agent", dir.path().to_path_buf());

        let night1 = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;
        assert_eq!(d.count(), 1);
        assert!(night1.problem, "{night1:?}");
        assert!(
            night1.leftover_note.contains("像金鑰") && night1.leftover_note.contains(".env"),
            "{night1:?}"
        );
        assert_eq!(git(dir.path(), &["ls-files", ".env"]), "", "never committed");

        let night2 = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;
        assert_eq!(d.count(), 1, "unchanged and already reported → not woken again: {night2:?}");
        assert!(!night2.problem, "{night2:?}");
        assert!(night2.leftover_note.contains("不再喚醒"), "{night2:?}");

        // Changed → new material again.
        std::fs::write(dir.path().join(".env"), "API=2\nMORE=1\n").unwrap();
        let night3 = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;
        assert_eq!(d.count(), 2, "{night3:?}");
    }

    #[tokio::test]
    async fn oversized_and_too_many_leftovers_are_declined() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        let big = vec![b'x'; (LEFTOVER_FILE_MAX_BYTES + 1) as usize];
        std::fs::write(dir.path().join("big.bin"), &big).unwrap();
        let d = CountingDispatcher::new();
        let a = agent_at("big-agent", dir.path().to_path_buf());
        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;
        assert!(res.leftover_note.contains("單檔超過"), "{res:?}");
        assert_eq!(git(dir.path(), &["ls-files", "big.bin"]), "");

        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::create_dir_all(dir.path().join("out")).unwrap();
        for i in 0..=LEFTOVER_NIGHT_MAX_FILES {
            std::fs::write(dir.path().join(format!("out/{i}.txt")), "x").unwrap();
        }
        let a = agent_at("many-agent", dir.path().to_path_buf());
        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;
        assert!(res.leftover_note.contains("一晚超過"), "{res:?}");
        assert!(res.leftover_note.contains("out "), "grouped by folder: {res:?}");
        assert_eq!(git(dir.path(), &["ls-files", "out"]), "", "none committed");
    }

    /// Another git repository inside the agent's: git lists it as one folder;
    /// committing that would add a bare pointer, so it is declined.
    #[tokio::test]
    async fn a_repository_inside_the_repository_is_declined_not_pointed_at() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        let inner = dir.path().join("tools/inner");
        std::fs::create_dir_all(&inner).unwrap();
        git(&inner, &["init", "--quiet"]);
        std::fs::write(inner.join("a.txt"), "x").unwrap();
        std::fs::write(dir.path().join("TLDR.md"), "changed\n").unwrap();
        let d = CountingDispatcher::new();
        let a = agent_at("nested-agent", dir.path().to_path_buf());

        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;

        assert!(res.leftover_note.contains("tools/inner/"), "{res:?}");
        assert!(res.leftover_note.contains("代提交 1 個"), "TLDR.md still committed: {res:?}");
        assert_eq!(git(dir.path(), &["ls-files", "tools"]), "");
    }

    /// git refusing the commit is not "stuck": the file is retried, and the
    /// agent woken again, the next night.
    #[tokio::test]
    async fn a_refused_leftover_commit_is_retried_the_next_night() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        let hook = dir.path().join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.path().join("TLDR.md"), "changed\n").unwrap();
        let d = CountingDispatcher::new();
        let a = agent_at("hook-agent", dir.path().to_path_buf());

        let night1 = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;
        assert!(night1.leftover_note.contains("提交失敗"), "{night1:?}");
        assert!(night1.leftover_note.contains("沒有輸出"), "a silent refusal still says so: {night1:?}");
        assert!(night1.problem);
        let night2 = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;
        assert_eq!(d.count(), 2, "retried, not parked: {night2:?}");
        assert!(night2.leftover_note.contains("提交失敗"), "reported again: {night2:?}");
    }

    /// An ordinary job named `review-stage1` writes a report whose name looks
    /// like kage's stage brief. The pre-wake record commit takes it by name,
    /// so its content has to be checked there too, or a key in it reaches
    /// history before the content check after the turn can refuse it.
    #[tokio::test]
    async fn a_stage_brief_lookalike_holding_a_key_is_not_committed_before_the_wake() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        let lookalike = "memory/briefs/2026-11-29/0830-review-stage1.md";
        std::fs::create_dir_all(dir.path().join(lookalike).parent().unwrap()).unwrap();
        std::fs::write(
            dir.path().join(lookalike),
            concat!("report\n-----BE", "GIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----\n"),
        )
        .unwrap();

        assert_eq!(commit_own_log(dir.path()).await, None);

        assert_eq!(git(dir.path(), &["ls-files", lookalike]), "", "the key never reached history");
        assert!(git(dir.path(), &["status", "--porcelain", "--untracked-files=all"]).contains("review-stage1.md"));
        // The log itself is still kage's to commit.
        assert_eq!(git(dir.path(), &["diff", "--name-only"]), "");

        // A real stage brief without a key still goes in.
        let fine = "memory/briefs/2026-11-29/0830-real-stage2.md";
        std::fs::write(dir.path().join(fine), "stage two\n").unwrap();
        assert_eq!(commit_own_log(dir.path()).await, None);
        assert_eq!(git(dir.path(), &["ls-files", fine]), fine);
    }

    /// Only the entries that match by pattern can be something an agent wrote:
    /// the fixed ones are read as kage wrote them, whatever the log quotes.
    #[tokio::test]
    async fn the_conversation_log_is_committed_even_when_it_quotes_a_key() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::write(
            dir.path().join("memory/conversation-log.jsonl"),
            concat!("{\"text\":\"-----BE", "GIN RSA PRIVATE KEY-----\"}\n"),
        )
        .unwrap();
        assert_eq!(commit_own_log(dir.path()).await, None);
        assert_eq!(git(dir.path(), &["status", "--porcelain"]), "");
    }

    /// The commit message lists the files; with hundreds of long paths in one
    /// `-m` argument git cannot even start. It lists the first hundred.
    #[tokio::test]
    async fn the_commit_message_for_a_big_batch_stays_short() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::create_dir_all(dir.path().join("out")).unwrap();
        let long = "n".repeat(200);
        for i in 0..150 {
            std::fs::write(dir.path().join(format!("out/{long}{i}.txt")), "x").unwrap();
        }
        let dirty = dirty_paths(dir.path()).await.unwrap();
        let dirty: Vec<DirtyPath> = dirty.into_iter().filter(|d| d.path.starts_with("out/")).collect();

        let done = commit_leftovers(dir.path(), &dirty).await;

        assert_eq!(done.committed.len(), 150, "{:?}", done.declined);
        let msg = git(dir.path(), &["log", "-1", "--format=%B"]);
        assert!(msg.len() < 14_000, "message is {} bytes", msg.len());
        let shown = msg.lines().filter(|l| l.starts_with("- ")).count();
        assert!((1..=100).contains(&shown), "{shown} names listed");
        assert!(shown < 150, "long names reach the byte cap before the count cap");
        assert!(msg.contains(&format!("另 {} 個未列出", 150 - shown)), "says how many were left out");
        assert_eq!(git(dir.path(), &["ls-files", "out"]).lines().count(), 150, "all of them are in the commit");
    }

    #[test]
    fn short_names_are_limited_by_count() {
        let rows: Vec<DirtyPath> = (0..150)
            .map(|i| DirtyPath { code: "??".into(), path: format!("a/{i}.txt"), orig: None })
            .collect();
        let refs: Vec<&DirtyPath> = rows.iter().collect();
        let list = commit_list(&refs);
        assert_eq!(list.lines().filter(|l| l.starts_with("- ")).count(), 100);
        assert!(list.contains("另 50 個未列出"), "{list}");
        assert!(!commit_list(&refs[..3]).contains("另"), "nothing left out, nothing said");
    }

    /// A staged rename declined because the old path was written again is
    /// stuck. The fingerprint has to include the old path: once the new file
    /// there is gone, the rename is committable although its own size, time
    /// and status letters did not change.
    #[tokio::test]
    async fn a_rename_declined_for_its_old_path_is_weighed_again_once_that_is_free() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::write(dir.path().join("draft.md"), "first\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "--quiet", "-m", "draft"]);
        git(dir.path(), &["mv", "draft.md", "filed.md"]);
        std::fs::write(dir.path().join("draft.md"), "a new draft\n").unwrap();
        let d = CountingDispatcher::new();
        let a = agent_at("rename-agent", dir.path().to_path_buf());

        let night1 = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;
        assert_eq!(d.count(), 1, "{night1:?}");
        assert!(!git(dir.path(), &["ls-tree", "-r", "--name-only", "HEAD"]).contains("filed.md"), "declined: {night1:?}");
        assert!(git(dir.path(), &["status", "--porcelain"]).contains("filed.md"), "declined: {night1:?}");
        let night2 = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;
        assert_eq!(d.count(), 1, "nothing changed: parked, not woken: {night2:?}");

        std::fs::remove_file(dir.path().join("draft.md")).unwrap();
        let night3 = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;
        assert_eq!(d.count(), 2, "the old path is free: weighed again: {night3:?}");
        assert_eq!(git(dir.path(), &["status", "--porcelain"]), "", "{night3:?}");
    }

    #[test]
    fn the_fingerprint_names_the_old_path_of_a_rename() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("filed.md"), "x\n").unwrap();
        let renamed = DirtyPath { code: "R ".into(), path: "filed.md".into(), orig: Some("draft.md".into()) };
        let before = fingerprint(dir.path(), &renamed);
        std::fs::write(dir.path().join("draft.md"), "again\n").unwrap();
        assert_ne!(before, fingerprint(dir.path(), &renamed));
    }

    /// A broken link at the old path of a rename is something written there:
    /// the fingerprint has to tell it from nothing, or declining the rename
    /// for it can never be undone by removing the link.
    #[test]
    fn a_dangling_link_at_the_old_path_of_a_rename_changes_the_fingerprint() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("filed.md"), "x\n").unwrap();
        let renamed = DirtyPath { code: "R ".into(), path: "filed.md".into(), orig: Some("draft.md".into()) };
        let free = fingerprint(dir.path(), &renamed);
        std::os::unix::fs::symlink("nowhere", dir.path().join("draft.md")).unwrap();
        assert_ne!(free, fingerprint(dir.path(), &renamed));
    }

    #[test]
    fn a_key_field_split_by_a_long_gap_is_still_seen() {
        let dir = tempdir().unwrap();
        let gap = " \n".repeat(2000);
        let d = lookalike_brief(dir.path(), format!("{{\"private_key\"{gap}: \"abc\"}}\n").as_bytes());
        assert!(holds_a_secret_by_pattern(dir.path(), &d));
    }

    /// Past the per-file limit the file is held unread, not pulled into memory.
    #[test]
    fn a_record_lookalike_past_the_size_limit_is_held_without_reading() {
        let dir = tempdir().unwrap();
        let d = lookalike_brief(dir.path(), &vec![b'a'; LEFTOVER_FILE_MAX_BYTES as usize + 1]);
        assert!(holds_a_secret_by_pattern(dir.path(), &d));
    }

    #[test]
    fn a_deleted_record_lookalike_is_not_held_back() {
        let dir = tempdir().unwrap();
        let d = lookalike_brief(dir.path(), b"x\n");
        std::fs::remove_file(dir.path().join(&d.path)).unwrap();
        let gone = DirtyPath { code: " D".into(), ..d };
        assert!(!holds_a_secret_by_pattern(dir.path(), &gone));
    }

    /// The index cannot be put back (another git holds its lock): the blob is
    /// given a ref instead, and the failure is reported.
    #[tokio::test]
    async fn blobs_of_an_index_that_cannot_be_restored_get_a_ref() {
        let dir = tempdir().unwrap();
        tracked_notice_queue(dir.path());
        let queue = "memory/briefs/.pending-notices";
        std::fs::write(dir.path().join(queue), "staged version\n").unwrap();
        git(dir.path(), &["add", "-f", queue]);
        let sha = git(dir.path(), &["rev-parse", &format!(":{queue}")]);
        let saved = run_git(dir.path(), &["ls-files", "-s", "-z", "--", queue]).await.unwrap();
        git(dir.path(), &["rm", "--cached", "-q", "-f", queue]);
        std::fs::write(dir.path().join(".git/index.lock"), "").unwrap();

        assert!(restore_index(dir.path(), &saved).await.is_err());

        assert_eq!(git(dir.path(), &["rev-parse", &format!("refs/kage/rescued-index/{sha}")]), sha);
    }

    #[test]
    fn the_head_update_failure_puts_the_index_back_through_restore_index() {
        let src = include_str!("maintenance.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let at = body.find(&["fn keep_scratch_out_", "of_git("].concat()).unwrap();
        let func = &body[at..];
        let cas = func.find("\"update-ref\", \"-m\", \"kage: untrack").unwrap();
        assert!(func[cas..cas + 600].contains(&["restore_", "index(repo, &saved)"].concat()), "更新 HEAD 失敗要還原索引");
    }

    fn lookalike_brief(dir: &Path, body: &[u8]) -> DirtyPath {
        let rel = "memory/briefs/2026-11-29/0830-review-stage1.md";
        std::fs::create_dir_all(dir.join(rel).parent().unwrap()).unwrap();
        std::fs::write(dir.join(rel), body).unwrap();
        DirtyPath { code: "??".into(), path: rel.into(), orig: None }
    }

    #[test]
    fn a_key_field_split_over_two_lines_is_still_seen_in_a_record_lookalike() {
        let dir = tempdir().unwrap();
        let d = lookalike_brief(dir.path(), b"{\n  \"private_key\"\n  : \"abc\"\n}\n");
        assert!(holds_a_secret_by_pattern(dir.path(), &d));
        let fine = lookalike_brief(dir.path(), b"{\n  \"private\"\n  : \"abc\"\n}\n");
        assert!(!holds_a_secret_by_pattern(dir.path(), &fine));
    }

    /// A link to a pipe must not be opened: with nobody writing, the open
    /// waits for ever while the agent's turn lock is held.
    #[test]
    fn a_link_to_a_pipe_is_not_opened_by_the_scan() {
        let dir = tempdir().unwrap();
        let rel = "memory/briefs/2026-11-29/0830-review-stage1.md";
        std::fs::create_dir_all(dir.path().join(rel).parent().unwrap()).unwrap();
        let fifo = dir.path().join("pipe");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        std::os::unix::fs::symlink(&fifo, dir.path().join(rel)).unwrap();
        let d = DirtyPath { code: "??".into(), path: rel.into(), orig: None };
        let (tx, rx) = std::sync::mpsc::channel();
        let root = dir.path().to_path_buf();
        std::thread::spawn(move || {
            let _ = tx.send(holds_a_secret_by_pattern(&root, &d));
        });
        let held = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("the scan did not block on the pipe");
        assert!(held, "not a plain file: not committed on a guess");
    }

    /// The monthly archive holds the log's own lines moved, so a key someone
    /// pasted into a turn does not stop it being committed (the log was).
    #[test]
    fn a_log_archive_quoting_a_key_is_not_held_back() {
        let dir = tempdir().unwrap();
        let rel = "memory/archive/conversation-log-2026-11.jsonl";
        std::fs::create_dir_all(dir.path().join(rel).parent().unwrap()).unwrap();
        std::fs::write(dir.path().join(rel), concat!("{\"text\":\"-----BE", "GIN OPENSSH PRIVATE KEY-----\"}\n")).unwrap();
        let d = DirtyPath { code: "??".into(), path: rel.into(), orig: None };
        assert!(!holds_a_secret_by_pattern(dir.path(), &d));
    }

    /// A file that only borrows the archive's name (never made by rotation)
    /// is read like any other record: a key in it holds it back.
    #[test]
    fn a_file_named_like_an_archive_but_not_rotated_is_scanned() {
        let dir = tempdir().unwrap();
        for rel in [
            "memory/archive/conversation-log-export.jsonl",
            "memory/archive/conversation-log-2026-11-extra.jsonl",
            "memory/archive/conversation-log-2026-1.jsonl",
            "memory/archive/conversation-log-.jsonl",
        ] {
            std::fs::create_dir_all(dir.path().join(rel).parent().unwrap()).unwrap();
            std::fs::write(dir.path().join(rel), concat!("-----BE", "GIN OPENSSH PRIVATE KEY-----\nFAKEFAKEFAKE\n")).unwrap();
            let d = DirtyPath { code: "??".into(), path: rel.into(), orig: None };
            assert!(holds_a_secret_by_pattern(dir.path(), &d), "{rel} must be scanned");
        }
    }

    /// The name rotation really writes is the one that skips the scan.
    #[test]
    fn a_rotated_archive_is_the_name_the_scan_skips() {
        let dir = tempdir().unwrap();
        let log = dir.path().join("memory/conversation-log.jsonl");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let line = concat!("{\"text\":\"-----BE", "GIN OPENSSH PRIVATE KEY-----\"}\n");
        std::fs::write(&log, line.repeat(300)).unwrap();
        let out = rotate_conversation_log(&log, 1024, 5, "2026-07").unwrap().unwrap();
        let rel = out.archive_path.strip_prefix(dir.path()).unwrap().to_string_lossy().into_owned();
        let d = DirtyPath { code: "??".into(), path: rel, orig: None };
        assert!(!holds_a_secret_by_pattern(dir.path(), &d));
    }

    /// HEAD cannot be moved (its branch is locked) after the index let go: the
    /// index is put back, so a version staged only there is still referenced.
    #[tokio::test]
    async fn a_failed_head_update_puts_the_index_entries_back() {
        let dir = tempdir().unwrap();
        tracked_notice_queue(dir.path());
        let queue = "memory/briefs/.pending-notices";
        std::fs::write(dir.path().join(queue), "staged version\n").unwrap();
        git(dir.path(), &["add", "-f", queue]);
        std::fs::write(dir.path().join(queue), "work version\n").unwrap();
        let before = git(dir.path(), &["ls-files", "-s", queue]);
        let head = git(dir.path(), &["rev-parse", "HEAD"]);
        let branch = git(dir.path(), &["symbolic-ref", "HEAD"]);
        std::fs::write(dir.path().join(".git").join(format!("{branch}.lock")), "").unwrap();

        let res = keep_scratch_out_of_git(dir.path()).await;

        assert!(res.is_err(), "{res:?}");
        assert_eq!(git(dir.path(), &["rev-parse", "HEAD"]), head);
        assert_eq!(git(dir.path(), &["ls-files", "-s", queue]), before, "the index entry is back");
    }

    /// Untracking moves HEAD only once the real index has let go: when the
    /// index is locked, HEAD stays where it was, instead of leaving the old
    /// queue staged as an addition against the new HEAD.
    #[tokio::test]
    async fn untracking_does_not_move_head_when_the_index_cannot_be_updated() {
        let dir = tempdir().unwrap();
        tracked_notice_queue(dir.path());
        let head = git(dir.path(), &["rev-parse", "HEAD"]);
        std::fs::write(dir.path().join(".git/index.lock"), "").unwrap();

        let res = keep_scratch_out_of_git(dir.path()).await;

        assert!(res.is_err(), "{res:?}");
        assert_eq!(git(dir.path(), &["rev-parse", "HEAD"]), head, "HEAD did not move");
        std::fs::remove_file(dir.path().join(".git/index.lock")).unwrap();
        assert_eq!(git(dir.path(), &["status", "--porcelain", "--untracked-files=no"]), "");
        // And the next night finishes the job.
        assert_eq!(keep_scratch_out_of_git(dir.path()).await.unwrap(), vec!["memory/briefs/.pending-notices".to_string()]);
    }

    /// Nothing else touches the repository while maintenance reads its state
    /// and then stages it: the agent's turn lock is taken before the first
    /// look and held to the end (a binding named `_`, or none, would let it go
    /// at once). That is why no second lock is needed between the status and
    /// the `git add`.
    #[test]
    fn the_agents_turn_lock_is_held_across_the_whole_maintenance() {
        let src = include_str!("maintenance.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let at = body.find("async fn run_agent_maintenance(").unwrap();
        let func = &body[at..];
        let lock = func.find(&["let Some(_agent_turn) = crate::bot::agent_turn::", "try_acquire("].concat()).expect("回合鎖要綁在 _agent_turn 上");
        let first = func.find("commit_own_log(&repo).await").unwrap();
        let after = func.find("save_stuck(&repo, &stuck_after)").unwrap();
        assert!(lock < first && first < after);
        // Letting it go early takes naming it again — `drop( _agent_turn )`,
        // `std::mem::drop(_agent_turn)`, a move into a call: with the spaces
        // gone, the binding must appear once in the whole stretch.
        let held: String = func[lock..after].split_whitespace().collect();
        assert_eq!(held.matches("_agent_turn").count(), 1, "回合鎖不能被提早放掉（再次出現這個名字）");
        // Nor by the end of the block it was taken in: no closing brace may
        // outnumber the opening ones from the lock to the last commit.
        let mut depth = 0i32;
        for c in func[lock..after].chars() {
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            assert!(depth >= 0, "回合鎖所在的區塊在維護做完之前就結束了");
        }
    }

    #[test]
    fn credentials_are_recognised_by_name_or_content() {
        for name in [".env", "config/.env.local", "prod.env", "id_ed25519", "key.pem", "gcal-token.json"] {
            assert!(looks_secret(name, b""), "{name}");
        }
        assert!(looks_secret("notes.md", concat!("-----BE", "GIN OPENSSH PRIVATE KEY-----\n").as_bytes()));
        assert!(looks_secret("sa.json", br#"{"private_key": "x"}"#));
        assert!(looks_secret("x.md", format!("bot {}:{}", 123456789, "A".repeat(35)).as_bytes()));
        assert!(!looks_secret("memory/日層-11-29.md", "今天討論了環境變數".as_bytes()));
        assert!(!looks_secret("TLDR.md", b"keep this short"));
    }

    /// Chinese is written without spaces, so a key can touch the words around
    /// it on both sides; `_` around it is Markdown for italics.
    #[test]
    fn a_key_is_found_between_words_written_without_spaces() {
        let keys = [
            ["AK", "IA", &"A1".repeat(8)].concat(),
            ["gh", "p_", &"a1".repeat(18)].concat(),
            ["github", "_pat_", &"a1".repeat(18)].concat(),
            ["xo", "xb-", &"1a".repeat(8)].concat(),
            ["s", "k-", &"a1".repeat(12)].concat(),
            ["AI", "za", &"a1b2c".repeat(7)].concat(),
            ["AI", "za", &"a1b2-".repeat(7)].concat(),
            ["1234567", "89:AA", &"abc".repeat(11)].concat(),
        ];
        for key in &keys {
            for text in [format!("{key}\n"), format!("key={key};"), format!("金鑰{key}已過期"), format!("_{key}_"), format!(r"\n{key}\n")] {
                assert!(secret_content(text.as_bytes()), "{text}");
            }
        }
        // Part of a longer ASCII word is still not a key.
        for text in ["a risk-assessment-for-the-next-release", "看過disk-usage-report-of-last-week了"] {
            assert!(!secret_content(text.as_bytes()), "{text}");
        }
    }

    /// The same check guards what kage commits on an agent's behalf.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_leftover_with_a_key_inside_a_chinese_sentence_is_not_committed() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        let key = ["gh", "p_", &"a1".repeat(18)].concat();
        std::fs::write(dir.path().join("notes.md"), format!("新的金鑰{key}先記在這裡\n")).unwrap();

        let (res, _) = woken_night(dir.path(), "notes-agent");

        assert_eq!(git(dir.path(), &["ls-files", "notes.md"]), "", "{res:?}");
        assert!(res.leftover_note.contains("像金鑰"), "{res:?}");
    }

    #[test]
    fn porcelain_z_keeps_chinese_names_and_both_sides_of_a_rename() {
        let raw = " M memory/日層.md\0R  new.md\0old.md\0?? 新 檔.md\0";
        let got = parse_porcelain_z(raw);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].path, "memory/日層.md");
        assert_eq!(got[1].path, "new.md");
        assert_eq!(got[1].orig.as_deref(), Some("old.md"));
        assert_eq!(got[2].path, "新 檔.md");
    }

    #[test]
    fn the_rotation_temp_file_is_the_listed_scratch_file() {
        assert_eq!(
            format!("{}.rotate.tmp", repo_files::CONVERSATION_LOG.rel),
            repo_files::LOG_ROTATE_TMP.rel
        );
    }

    /// 呼叫點守衛：喚醒成功之後要再看一次並代提交；暫存檔的排除要在 dirty 判斷之前。
    #[test]
    fn the_nightly_run_looks_again_after_the_turn() {
        let src = include_str!("maintenance.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let run = &body[body.find("async fn run_agent_maintenance(").expect("run")..];
        let dispatched = run.find("WakeStep::Dispatched { .. } =>").expect("dispatched arm");
        let skipped = run.find("WakeStep::Skipped(reason) =>").expect("skipped arm");
        let leftovers = run.find(&["commit_left", "overs(&repo, &after)"].concat()).expect("leftover step");
        assert!(dispatched < leftovers && leftovers < skipped, "only after a dispatched turn");
        let scratch = run.find(&["keep_scratch_out", "_of_git(&repo)"].concat()).expect("scratch step");
        let check = run.find("match dirty_paths(&repo).await").expect("dirty check");
        assert!(scratch < check);
        assert!(run.contains(&["save_st", "uck(&repo, &stuck_after)"].concat()));
    }

    // --- review round: git edge cases -------------------------------------

    fn woken_night(dir: &Path, name: &str) -> (AgentMaintenanceResult, usize) {
        let d = CountingDispatcher::new();
        let a = agent_at(name, dir.to_path_buf());
        let rt = tokio::runtime::Handle::current();
        let res = tokio::task::block_in_place(|| {
            rt.block_on(run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()))
        });
        (res, d.count())
    }

    /// A staged deletion and a staged rename are committed for the agent: the
    /// old paths are not handed to `git add` (which would fail the batch).
    #[tokio::test(flavor = "multi_thread")]
    async fn staged_deletions_and_renames_are_committed_for_the_agent() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::write(dir.path().join("a.md"), "a\n").unwrap();
        std::fs::write(dir.path().join("b.md"), "b\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "--quiet", "-m", "two files"]);
        git(dir.path(), &["rm", "--quiet", "a.md"]);
        git(dir.path(), &["mv", "b.md", "b2.md"]);

        let (res, woken) = woken_night(dir.path(), "staged-agent");

        assert_eq!(woken, 1);
        assert_eq!(git(dir.path(), &["status", "--porcelain"]), "", "{res:?}");
        let changed = git(dir.path(), &["show", "--name-status", "--format=", "HEAD"]);
        assert!(changed.contains("D\ta.md") && changed.contains("b.md\tb2.md"), "{changed}");
    }

    /// Staged and work-tree versions differ: committing would throw away the
    /// staged one, so it is declined and the staged content survives.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_partly_staged_file_is_declined_and_its_staging_survives() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::write(dir.path().join("draft.md"), "v1\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "--quiet", "-m", "draft"]);
        std::fs::write(dir.path().join("draft.md"), "staged draft\n").unwrap();
        git(dir.path(), &["add", "draft.md"]);
        std::fs::write(dir.path().join("draft.md"), "v1\n").unwrap();

        let (res, _) = woken_night(dir.path(), "partly-agent");

        assert!(res.leftover_note.contains("暫存的版本和工作區不同"), "{res:?}");
        assert_eq!(git(dir.path(), &["show", ":draft.md"]), "staged draft");
    }

    /// The whole file is scanned, not its first 64 KiB.
    #[test]
    fn a_key_deep_inside_a_file_is_still_found() {
        let mut body = vec![b'a'; 100 * 1024];
        body.extend_from_slice(concat!("\n-----BE", "GIN RSA PRIVATE KEY-----\n").as_bytes());
        assert!(secret_content(&body));
    }

    /// A record folder can catch a file the agent dropped there; one that
    /// looks like a credential is not swept into kage's own commit.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_credential_inside_a_record_folder_is_not_committed_as_a_record() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::write(dir.path().join("memory/archive/.env"), "KEY=1\n").unwrap();

        let (res, _) = woken_night(dir.path(), "archive-env-agent");

        assert_eq!(git(dir.path(), &["ls-files", "memory/archive/.env"]), "", "{res:?}");
        assert!(res.leftover_note.contains("像金鑰"), "{res:?}");
    }

    /// A scratch file that is only staged (here: before the first commit) is
    /// unstaged, so it cannot ride into the agent's next commit.
    #[tokio::test]
    async fn a_scratch_file_staged_before_the_first_commit_is_unstaged() {
        let dir = tempdir().unwrap();
        git(dir.path(), &["init", "--quiet"]);
        std::fs::create_dir_all(dir.path().join("memory/briefs")).unwrap();
        std::fs::write(dir.path().join("memory/briefs/.pending-notices"), "n\n").unwrap();
        git(dir.path(), &["add", "-A"]);

        let untracked = keep_scratch_out_of_git(dir.path()).await.unwrap();

        assert_eq!(untracked, vec!["memory/briefs/.pending-notices".to_string()]);
        assert_eq!(git(dir.path(), &["ls-files"]), "");
        assert_eq!(git(dir.path(), &["status", "--porcelain"]), "");
    }

    /// In a linked work tree git reads the exclude file from the common
    /// directory; that is where the lines go.
    #[tokio::test]
    async fn a_linked_work_tree_gets_its_excludes_where_git_reads_them() {
        let dir = tempdir().unwrap();
        let main = dir.path().join("main");
        std::fs::create_dir_all(&main).unwrap();
        repo_with_a_new_log_line(&main);
        git(&main, &["add", "-A"]);
        git(&main, &["commit", "--quiet", "-m", "log"]);
        let wt = dir.path().join("wt");
        git(&main, &["worktree", "add", "--quiet", wt.to_str().unwrap()]);

        keep_scratch_out_of_git(&wt).await.unwrap();
        std::fs::create_dir_all(wt.join("memory/briefs")).unwrap();
        std::fs::write(wt.join("memory/briefs/.pending-notices"), "n\n").unwrap();

        assert_eq!(git(&wt, &["status", "--porcelain"]), "");
    }

    /// The stuck-file marker is never written through a link put in its place.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_stuck_marker_does_not_write_through_a_link() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::write(dir.path().join("SUMMARY.md"), "keep me\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "--quiet", "-m", "summary"]);
        std::os::unix::fs::symlink("../../SUMMARY.md", dir.path().join("memory/archive/.maintenance-stuck.json"))
            .unwrap();
        std::fs::write(dir.path().join(".env"), "KEY=1\n").unwrap();

        let (res, _) = woken_night(dir.path(), "link-agent");

        assert!(res.leftover_note.contains(".env"), "{res:?}");
        assert_eq!(std::fs::read_to_string(dir.path().join("SUMMARY.md")).unwrap(), "keep me\n");
    }

    // --- review round 1 (PR gate) ------------------------------------------

    /// Only the rotated logs in `memory/archive` are kage's. An agent file
    /// there goes through the leftover checks — content included.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_agent_file_in_the_archive_folder_gets_the_content_check() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::write(
            dir.path().join("memory/archive/debug.md"),
            concat!("trace\n-----BE", "GIN OPENSSH PRIVATE KEY-----\nxx\n"),
        )
        .unwrap();

        let (res, woken) = woken_night(dir.path(), "archive-agent");

        assert_eq!(woken, 1, "an agent file is new material: {res:?}");
        assert_eq!(git(dir.path(), &["ls-files", "memory/archive/debug.md"]), "");
        assert!(res.leftover_note.contains("像金鑰"), "{res:?}");
    }

    /// A kage record whose staged and work-tree versions differ is not swept
    /// into kage's own commit; the staged version survives.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_partly_staged_record_is_not_overwritten() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        let html = dir.path().join("memory/briefs/2026-11-29/0830-x-report.html");
        std::fs::create_dir_all(html.parent().unwrap()).unwrap();
        std::fs::write(&html, "v1").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "--quiet", "-m", "report"]);
        std::fs::write(&html, "staged edit").unwrap();
        git(dir.path(), &["add", "-A"]);
        std::fs::write(&html, "regenerated").unwrap();

        let (res, _) = woken_night(dir.path(), "record-mm-agent");

        assert_eq!(
            git(dir.path(), &["show", ":memory/briefs/2026-11-29/0830-x-report.html"]),
            "staged edit",
            "{res:?}"
        );
    }

    /// `git rm` then a new file at the same path: two entries, one path —
    /// committing the work tree would discard the staged deletion's intent.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_staged_deletion_with_a_new_file_in_its_place_is_declined() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::write(dir.path().join("draft.md"), "old\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "--quiet", "-m", "draft"]);
        git(dir.path(), &["rm", "--quiet", "draft.md"]);
        std::fs::write(dir.path().join("draft.md"), "new\n").unwrap();

        let (res, _) = woken_night(dir.path(), "recreate-agent");

        assert!(res.leftover_note.contains("暫存的版本和工作區不同"), "{res:?}");
        assert!(!res.leftover_note.contains("kage 代提交"), "{res:?}");
        assert_eq!(git(dir.path(), &["show", "HEAD:draft.md"]), "old", "nothing committed over it");
    }

    /// Staging a declined file changes its fingerprint: it is new material.
    #[tokio::test(flavor = "multi_thread")]
    async fn staging_a_declined_file_makes_it_new_again() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::write(dir.path().join("draft.md"), "v1\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "--quiet", "-m", "draft"]);
        std::fs::write(dir.path().join("draft.md"), "staged\n").unwrap();
        git(dir.path(), &["add", "draft.md"]);
        std::fs::write(dir.path().join("draft.md"), "v1\n").unwrap();
        let (night1, _) = woken_night(dir.path(), "restage-agent");
        assert!(night1.leftover_note.contains("暫存的版本和工作區不同"), "{night1:?}");

        // The agent settles it: staged = work tree.
        git(dir.path(), &["add", "draft.md"]);
        std::fs::write(dir.path().join("draft.md"), "settled\n").unwrap();
        git(dir.path(), &["add", "draft.md"]);
        let (night2, woken) = woken_night(dir.path(), "restage-agent");

        assert_eq!(woken, 1, "{night2:?}");
        assert_eq!(git(dir.path(), &["status", "--porcelain"]), "", "{night2:?}");
    }

    /// Declined for the batch size only: once the batch fits, it is weighed
    /// again instead of staying parked.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_batch_that_shrinks_under_the_limit_is_committed() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::create_dir_all(dir.path().join("out")).unwrap();
        for i in 0..=LEFTOVER_NIGHT_MAX_FILES {
            std::fs::write(dir.path().join(format!("out/{i}.txt")), "x").unwrap();
        }
        // Declined on its own; it does not count towards the batch.
        std::fs::write(dir.path().join("big.bin"), vec![b'x'; (LEFTOVER_FILE_MAX_BYTES + 1) as usize]).unwrap();
        let (night1, _) = woken_night(dir.path(), "shrink-agent");
        assert!(night1.leftover_note.contains("一晚超過"), "{night1:?}");
        let (night2, woken) = woken_night(dir.path(), "shrink-agent");
        assert_eq!(woken, 0, "still too big and unchanged: {night2:?}");

        std::fs::remove_file(dir.path().join("out/0.txt")).unwrap();
        let (night3, woken) = woken_night(dir.path(), "shrink-agent");

        assert_eq!(woken, 1, "{night3:?}");
        assert!(night3.leftover_note.contains(&format!("代提交 {LEFTOVER_NIGHT_MAX_FILES} 個")), "{night3:?}");
    }

    // --- review round 2 (PR gate) ------------------------------------------

    /// `git mv a b`, then a new file with a key at the old name: the rename's
    /// old side is that new file now, so neither is committed — the key never
    /// rides in on the rename.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rename_does_not_carry_a_new_file_at_its_old_name() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::write(dir.path().join("draft.md"), "plain\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "--quiet", "-m", "draft"]);
        git(dir.path(), &["mv", "draft.md", "filed.md"]);
        std::fs::write(dir.path().join("draft.md"), concat!("-----BE", "GIN RSA PRIVATE KEY-----\nxx\n")).unwrap();

        let (res, _) = woken_night(dir.path(), "rename-agent");

        assert_eq!(git(dir.path(), &["show", "HEAD:draft.md"]), "plain", "{res:?}");
        assert!(!git(dir.path(), &["log", "-p", "--format="]).contains("PRIVATE KEY"));
    }

    /// A staged deletion of a kage record with the file regenerated in place
    /// is not swept into kage's own commit; the staged deletion stays.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_staged_deletion_of_a_regenerated_record_is_left_alone() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::write(dir.path().join("memory/rolling-summary.md"), "old\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "--quiet", "-m", "summary"]);
        git(dir.path(), &["rm", "--quiet", "memory/rolling-summary.md"]);
        std::fs::write(dir.path().join("memory/rolling-summary.md"), "regenerated\n").unwrap();

        let (res, _) = woken_night(dir.path(), "regen-agent");

        assert_eq!(git(dir.path(), &["show", "HEAD:memory/rolling-summary.md"]), "old", "{res:?}");
        assert_eq!(git(dir.path(), &["ls-files", "memory/rolling-summary.md"]), "", "deletion still staged");
    }

    // --- nightly turns are held to their own limit -------------------------

    /// Records how long each nightly turn would be allowed to run.
    #[derive(Default)]
    struct LimitDispatcher(std::sync::Mutex<Vec<(String, std::time::Duration)>>);
    #[async_trait::async_trait]
    impl AgentDispatcher for LimitDispatcher {
        async fn dispatch(
            &self,
            _a: &LoadedAgent,
            _r: &str,
            t: &str,
        ) -> Result<AgentResponse, DispatchError> {
            use crate::bot::turn_control::{tests::limit_in_force, TURN_LIMIT};
            self.0.lock().unwrap().push((t.to_string(), limit_in_force(TURN_LIMIT)));
            Ok(AgentResponse::text_only("done"))
        }
    }

    /// The nightly job holds every lane, so a turn stuck on a question nobody
    /// is there to answer keeps all other scheduled work waiting. Both nightly
    /// turns — tidying the memory, and asking about a misplaced skill — get an
    /// hour, however long an ordinary turn may run.
    #[tokio::test]
    async fn both_nightly_turns_get_an_hour_not_the_ordinary_turn_limit() {
        let dir = tempdir().unwrap();
        repo_with_a_new_log_line(dir.path());
        std::fs::write(dir.path().join("memory/new.md"), "new\n").unwrap();
        let stray = dir.path().join(".claude/skills/stray/SKILL.md");
        std::fs::create_dir_all(stray.parent().unwrap()).unwrap();
        std::fs::write(&stray, "---\nname: stray\n---\n").unwrap();
        let d = LimitDispatcher::default();
        let a = agent_at("limit-agent", dir.path().to_path_buf());

        run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;

        let seen = d.0.lock().unwrap();
        assert_eq!(seen.len(), 2, "one tidy turn, one about the skill: {seen:?}");
        assert!(seen[1].0.contains("stray"), "{seen:?}");
        let hour = std::time::Duration::from_secs(3600);
        for (prompt, limit) in seen.iter() {
            assert!(*limit <= hour && *limit + std::time::Duration::from_secs(60) > hour, "{limit:?} for {prompt}");
        }
    }

    // --- the wake prompt names the files ----------------------------------

    struct PromptDispatcher(std::sync::Mutex<Vec<String>>);
    #[async_trait::async_trait]
    impl AgentDispatcher for PromptDispatcher {
        async fn dispatch(
            &self,
            _a: &LoadedAgent,
            _r: &str,
            t: &str,
        ) -> Result<AgentResponse, DispatchError> {
            self.0.lock().unwrap().push(t.to_string());
            Ok(AgentResponse::text_only("done"))
        }
    }

    #[tokio::test]
    async fn stray_tokens_wake_a_clean_repo_before_rotation_and_combine_with_a_dirty_wake() {
        for (count, dirty) in [(4, false), (5, false), (5, true)] {
            let dir = tempdir().unwrap();
            let repo = dir.path().join("agents/stray-test");
            std::fs::create_dir_all(&repo).unwrap();
            repo_with_a_new_log_line(&repo);
            let row = serde_json::json!({
                "ts": "2026-11-01T03:00:00+08:00", "role": "agent",
                "text": "count 檢查。".repeat(count), "superseded_text": "count 先查。",
                "stray_removed": 12,
            });
            let user = serde_json::json!({
                "ts": "2026-11-01T03:00:01+08:00", "role": "user",
                "text": "count 保留。".repeat(100),
            });
            std::fs::write(
                repo.join("memory/conversation-log.jsonl"),
                format!("{row}\n{user}\n"),
            ).unwrap();
            if dirty {
                std::fs::write(repo.join("TLDR.md"), "待處理").unwrap();
            }
            let a = agent_at("stray-test", repo.clone());
            let d = PromptDispatcher(Default::default());
            let mut spec = quiet_spec();
            spec.log_rotate_kb = 1;
            spec.log_keep_tail_lines = 1;
            let result = run_agent_maintenance(&spec, &a, &d, &NullAudit, now_tw(), dir.path()).await;
            assert!(result.rotate_note.contains("移 1 行"), "{result:?}");
            let prompts = d.0.lock().unwrap();
            assert_eq!(prompts.len(), usize::from(count >= 5), "{prompts:?} / {result:?}");
            if let Some(prompt) = prompts.first() {
                assert!(prompt.contains("怪字檢查") && prompt.contains("count"), "{prompt}");
                assert_eq!(prompt.contains("git status --porcelain"), dirty, "{prompt}");
            }
            let report = build_report(&[result]);
            assert!(report.contains("怪字") && report.contains("拿掉 12 次"), "{report}");
        }
    }

    struct StrayDecisionDispatcher {
        fail: bool,
        prompts: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl AgentDispatcher for StrayDecisionDispatcher {
        async fn dispatch(
            &self,
            agent: &LoadedAgent,
            _role: &str,
            prompt: &str,
        ) -> Result<AgentResponse, DispatchError> {
            self.prompts.lock().unwrap().push(prompt.to_string());
            std::fs::write(
                repo_files::STRAY_TOKENS.path(&agent.handle.repo_path),
                "strip: Count\nkeep: rust\n",
            ).unwrap();
            if self.fail {
                Err(DispatchError::NoOutput { agent: agent.handle.name.clone(), vendor: None })
            } else {
                Ok(AgentResponse::text_only("完成"))
            }
        }
    }

    #[tokio::test]
    async fn stray_token_decisions_are_removed_only_after_successful_dispatch() {
        for fail in [true, false] {
            let dir = tempdir().unwrap();
            let repo = dir.path().join("custom-repo");
            std::fs::create_dir(&repo).unwrap();
            repo_with_a_new_log_line(&repo);
            let row = serde_json::json!({
                "ts": "2026-11-01T03:00:00+08:00", "role": "agent",
                "text": "count 查。rust 技術詞。maybe 再確認。".repeat(5),
            });
            std::fs::write(repo_files::CONVERSATION_LOG.path(&repo), format!("{row}\n")).unwrap();
            let d = StrayDecisionDispatcher { fail, prompts: Default::default() };
            let a = agent_at("stray-decision", repo.clone());
            let result = run_agent_maintenance(&quiet_spec(), &a, &d, &NullAudit, now_tw(), dir.path()).await;
            let prompts = d.prompts.lock().unwrap();
            assert_eq!(prompts.len(), 1, "{result:?}");
            for word in ["count", "rust", "maybe"] {
                assert!(prompts[0].contains(&format!("- {word}（5 次）")), "{prompts:?}");
            }
            if !fail {
                // The list the turn left uncommitted is committed like any
                // other leftover: its name must not look like a credential.
                let list = repo_files::STRAY_TOKENS.rel;
                assert_eq!(git(&repo, &["ls-files", list]), list, "{result:?}");
                assert!(!result.problem, "{result:?}");
            }

            let path = dir.path().join("stray-tokens/stray-decision.json");
            let state: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            let candidates = state["candidates"].as_object().unwrap();
            assert!(candidates.contains_key("maybe"), "{candidates:?}");
            assert_eq!(candidates.contains_key("count"), fail, "{candidates:?}");
            assert_eq!(candidates.contains_key("rust"), fail, "{candidates:?}");
            let report = build_report(&[result]);
            assert_eq!(report.contains("怪字："), !fail, "{report}");
            if !fail {
                assert!(report.contains("新判定：拿掉 1 個（count）、正常 1 個（rust）"), "{report}");
            }
        }
    }

    /// 呼叫點：叫醒時送出的提示真的列出叫醒它的檔，並規定逐檔處理、收工前確認乾淨。
    #[tokio::test]
    async fn the_wake_prompt_names_the_files_and_what_done_means() {
        let d = PromptDispatcher(Default::default());
        let a = agent_at("prompt-agent", PathBuf::from("/tmp"));
        let step = wake_if_dirty(&MaintenanceSpec::default(), &a, " M TLDR.md\n?? memory/新筆記.md\n", &d, &[], None, None, None).await;
        assert!(matches!(step, WakeStep::Dispatched { .. }));
        let sent = d.0.lock().unwrap().pop().expect("dispatched");
        assert!(sent.contains("`M TLDR.md`") || sent.contains("` M TLDR.md`"), "{sent}");
        assert!(sent.contains("memory/新筆記.md"), "{sent}");
        assert!(sent.contains("git status --porcelain"), "{sent}");
        assert!(sent.contains(".gitignore"), "{sent}");
    }

    #[test]
    fn a_long_list_is_cut_and_summarised_by_folder() {
        let many: String = (0..100).map(|i| format!("?? out/{i}.txt\n")).collect();
        let note = wake_files_note(&many);
        assert!(note.contains("共 100 個"));
        assert!(note.contains("另有 60 個（out 60）"), "{note}");
        assert_eq!(wake_files_note(""), "");
    }

    // --- commits that never reach the remote -------------------------------

    #[derive(Default)]
    struct SeenAudit(std::sync::Mutex<Vec<AuditEvent>>);
    impl AuditSink for SeenAudit {
        fn append(&self, event: &AuditEvent) -> std::io::Result<()> {
            self.0.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    /// A nightly turn that works in the repository, then replies.
    struct TurnDispatcher {
        work: fn(&Path),
        reply: &'static str,
    }
    #[async_trait::async_trait]
    impl AgentDispatcher for TurnDispatcher {
        async fn dispatch(
            &self,
            a: &LoadedAgent,
            _r: &str,
            _t: &str,
        ) -> Result<AgentResponse, DispatchError> {
            (self.work)(&a.handle.repo_path);
            Ok(AgentResponse::text_only(self.reply))
        }
    }

    /// [`repo_with_a_new_log_line`] whose first commit is on a remote.
    fn repo_with_a_remote(tmp: &Path) -> PathBuf {
        let repo = tmp.join("repo");
        repo_with_a_new_log_line(&repo);
        git(tmp, &["init", "--quiet", "--bare", "remote.git"]);
        git(&repo, &["remote", "add", "origin", "../remote.git"]);
        git(&repo, &["push", "--quiet", "-u", "origin", "HEAD"]);
        repo
    }

    /// A commit made nine days ago that was never pushed.
    fn commit_nine_days_ago(repo: &Path) {
        let date = format!("{} +0000", (Utc::now() - TimeDelta::days(9)).timestamp());
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["commit", "--quiet", "--allow-empty", "-m", "nine days ago"])
            .env("GIT_COMMITTER_DATE", &date)
            .env("GIT_AUTHOR_DATE", &date)
            .status()
            .unwrap();
        assert!(out.success());
    }

    /// Whether one nightly run counts as clean and everything it sends, with
    /// a healthy login and nothing else to report.
    async fn sent_reports(
        report: ReportMode,
        agent: &LoadedAgent,
        dispatcher: &dyn AgentDispatcher,
        data: &Path,
        mirror_src: Option<&Path>,
    ) -> (bool, Vec<String>) {
        sent_reports_of(report, std::slice::from_ref(agent), dispatcher, data, mirror_src, |_| true).await
    }

    /// [`sent_reports`] for several agents; `accepted` says whether the n-th
    /// message (from 1) is delivered.
    async fn sent_reports_of(
        report: ReportMode,
        agents: &[LoadedAgent],
        dispatcher: &dyn AgentDispatcher,
        data: &Path,
        mirror_src: Option<&Path>,
        accepted: impl Fn(usize) -> bool,
    ) -> (bool, Vec<String>) {
        let login = serde_json::json!({
            "loggedIn": true,
            "subscriptionType": "max",
            "loginExpiresAt": (Utc::now() + TimeDelta::days(30)).to_rfc3339(),
        });
        let spec = MaintenanceSpec {
            disk_cleanup: false,
            disk_warn_free_gib: Some(0),
            report,
            ..Default::default()
        };
        let mut sent = Vec::new();
        let clean = run_maintenance_with(
            &spec,
            agents,
            dispatcher,
            &NullAudit,
            Some(&agents[0].handle.name),
            data,
            mirror_src,
            async { parse_auth_status(&login.to_string()).unwrap() },
            |report| {
                sent.push(report);
                std::future::ready(accepted(sent.len()))
            },
        )
        .await;
        (clean, sent)
    }

    /// `(i/n)` at the start of each message, and the text without it.
    fn numbered_parts(sent: &[String]) -> Vec<&str> {
        let numbered = |(i, part): (usize, &String)| part.starts_with(&format!("({}/{})\n", i + 1, sent.len()));
        assert!(sent.iter().enumerate().all(numbered), "{sent:?}");
        sent.iter().map(|part| part.split_once('\n').unwrap().1).collect()
    }

    /// Telegram refuses a longer message outright, which would lose the whole
    /// report on the night with the most to say.
    #[tokio::test]
    async fn a_report_too_long_for_one_message_is_sent_in_parts() {
        let tmp = tempdir().unwrap();
        let reason = "遠端拒絕了這次推送".repeat(20);
        let reply: &'static str = format!("未推送原因：{reason}").leak();
        let d = TurnDispatcher {
            work: |repo| {
                git(repo, &["add", "-A"]);
                git(repo, &["commit", "--quiet", "-m", "tidy"]);
            },
            reply,
        };
        let agents: Vec<LoadedAgent> = (0..24)
            .map(|i| {
                let home = tmp.path().join(format!("home-{i}"));
                std::fs::create_dir(&home).unwrap();
                let repo = repo_with_a_remote(&home);
                // kage's own push fails as well, so every agent has a line.
                refuse_pushes(&repo);
                std::fs::write(repo.join("memory/new.md"), "new\n").unwrap();
                agent_at(&format!("agent-{i:02}"), repo)
            })
            .collect();

        let (clean, sent) =
            sent_reports_of(ReportMode::OnProblem, &agents, &d, tmp.path(), None, |_| true).await;

        assert!(!clean);
        assert!(sent.len() > 1, "too long for one message: {sent:?}");
        for part in &sent {
            assert!(part.chars().count() <= crate::bot::tg_sender::MAX_CHARS_PER_MSG, "{}", part.chars().count());
        }
        let whole = numbered_parts(&sent).concat();
        assert!(whole.starts_with("🌙 夜間記憶維護完成：0 正常．24 問題"), "{whole}");
        for a in &agents {
            assert!(whole.contains(&format!("⚠ {}\n", a.handle.name)), "{} is missing", a.handle.name);
        }
        let quoted = format!("整理回合說「{}…」", reason.chars().take(120).collect::<String>());
        assert_eq!(whole.matches(&quoted).count(), agents.len(), "{whole}");
    }

    /// One refused part does not hold back the others, and the night is not
    /// recorded as delivered.
    #[tokio::test]
    async fn a_refused_part_makes_the_run_fail_but_the_rest_still_goes_out() {
        let tmp = tempdir().unwrap();
        let repo = repo_with_a_remote(tmp.path());
        git(&repo, &["commit", "--quiet", "-am", "log"]);
        git(&repo, &["push", "--quiet"]);
        let agents: Vec<LoadedAgent> =
            (0..20).map(|i| agent_at(&format!("{i}{}", "Q".repeat(200)), repo.clone())).collect();
        let d = CountingDispatcher::new();
        let night = async |refused: usize| {
            sent_reports_of(ReportMode::Always, &agents, &d, tmp.path(), None, |n| n != refused).await
        };

        let (clean, sent) = night(0).await;
        assert!(clean && sent.len() > 1, "every part was accepted: {sent:?}");
        let total = sent.len();
        assert_eq!(numbered_parts(&sent).concat().matches('Q').count(), 4000, "nothing is dropped");
        for refused in 1..=total {
            let (clean, sent) = night(refused).await;
            assert!(!clean, "part {refused} was refused");
            assert_eq!(sent.len(), total, "part {refused} was refused");
        }
    }

    /// Make every push from `repo` fail, the way a remote that refuses does.
    fn refuse_pushes(repo: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let hook = repo.join(".git/hooks/pre-push");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\necho 'remote: refused for the test' >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn only_here(repo: &Path) -> String {
        git(repo, &["rev-list", "--count", "@{u}..HEAD"])
    }

    #[tokio::test]
    async fn a_turn_that_does_not_push_is_in_the_report_that_night_with_its_reason() {
        let tmp = tempdir().unwrap();
        let repo = repo_with_a_remote(tmp.path());
        refuse_pushes(&repo);
        std::fs::write(repo.join("memory/new.md"), "new\n").unwrap();
        let a = agent_at("holds-back", repo);
        let d = TurnDispatcher {
            work: |repo| {
                git(repo, &["add", "-A"]);
                git(repo, &["commit", "--quiet", "-m", "tidy"]);
            },
            reply: "整理好了。\n未推送原因：the remote refused the push",
        };

        let (clean, sent) = sent_reports(ReportMode::OnProblem, &a, &d, tmp.path(), None).await;

        assert!(!clean);
        assert_eq!(sent.len(), 1, "unpushed commits alone must send the report");
        assert!(sent[0].contains("1 問題") && sent[0].contains("⚠ holds-back"), "{}", sent[0]);
        let line = sent[0].lines().find(|l| l.starts_with("・推送：")).expect("a line of its own");
        assert!(line.contains("2 筆"), "the log commit and the turn's own: {line}");
        assert!(line.contains("the remote refused the push"), "{line}");
        assert!(line.contains("kage 推送失敗") && line.contains("refused for the test"), "kage tried as well: {line}");
    }

    /// Call site: what the turn committed and could not push, kage pushes
    /// right after it — together with its own commit of the log.
    #[tokio::test]
    async fn what_the_turn_could_not_push_kage_pushes_that_night() {
        let tmp = tempdir().unwrap();
        let repo = repo_with_a_remote(tmp.path());
        std::fs::write(repo.join("memory/new.md"), "new\n").unwrap();
        let a = agent_at("blocked-agent", repo.clone());
        let d = TurnDispatcher {
            work: |repo| {
                git(repo, &["add", "-A"]);
                git(repo, &["commit", "--quiet", "-m", "tidy"]);
            },
            reply: "整理好了。\n未推送原因：the push was not allowed in this turn",
        };
        let audit = SeenAudit::default();
        let spec = MaintenanceSpec::default();

        let res = run_agent_maintenance(&spec, &a, &d, &audit, now_tw(), tmp.path()).await;

        assert_eq!(only_here(&repo), "0", "both commits are on the remote: {res:?}");
        assert_eq!(res.push_note, "", "nothing is left to report: {res:?}");
        assert!(!res.problem, "{res:?}");
        let seen = audit.0.lock().unwrap();
        let event = seen.iter().find(|e| e.data["action"] == "push").expect("the push is on record");
        assert!(matches!(event.event_type, EventType::Dispatch), "{event:?}");
        assert_eq!(event.data["detail"]["commits"], 2, "{event:?}");
    }

    /// Call site: a turn that asks for tonight's commits to stay here is
    /// obeyed, and the report says so.
    #[tokio::test]
    async fn a_turn_that_asks_to_hold_keeps_kage_from_pushing() {
        let tmp = tempdir().unwrap();
        let repo = repo_with_a_remote(tmp.path());
        std::fs::write(repo.join("memory/new.md"), "new\n").unwrap();
        let a = agent_at("careful-agent", repo.clone());
        let d = TurnDispatcher {
            work: |repo| {
                git(repo, &["add", "-A"]);
                git(repo, &["commit", "--quiet", "-m", "tidy"]);
            },
            reply: "整理好了。\n先不要推：a note quotes something that should stay on this machine",
        };
        let spec = MaintenanceSpec::default();

        let res = run_agent_maintenance(&spec, &a, &d, &NullAudit, now_tw(), tmp.path()).await;

        assert_eq!(only_here(&repo), "2", "nothing was pushed: {res:?}");
        assert!(res.problem, "{res:?}");
        assert!(res.push_note.contains("先不要推") && res.push_note.contains("should stay on this machine"), "{res:?}");
        assert!(!res.push_note.contains("kage 推送失敗"), "kage did not try: {res:?}");
    }

    /// Call site: a commit that adds something shaped like a key is not sent,
    /// and the report names the file.
    #[tokio::test]
    async fn a_key_in_tonights_commits_is_not_pushed_and_is_named() {
        let tmp = tempdir().unwrap();
        let repo = repo_with_a_remote(tmp.path());
        let key = ["gh", "p_", &"a".repeat(36)].concat();
        std::fs::write(repo.join("memory/pasted.md"), format!("{key}\n")).unwrap();
        git(&repo, &["add", "memory/pasted.md"]);
        git(&repo, &["commit", "--quiet", "-m", "note"]);
        let a = agent_at("pasted-agent", repo.clone());
        let d = CountingDispatcher::new();
        let spec = MaintenanceSpec::default();

        let res = run_agent_maintenance(&spec, &a, &d, &NullAudit, now_tw(), tmp.path()).await;

        assert_eq!(only_here(&repo), "2", "the note and the log commit stay here: {res:?}");
        assert!(res.problem, "{res:?}");
        assert!(res.push_note.contains("像金鑰") && res.push_note.contains("memory/pasted.md"), "{res:?}");
        assert!(!res.push_note.contains(&key), "{res:?}");
    }

    /// A turn that commits what it finds and replies with `reply`.
    fn committing_turn(reply: &'static str) -> TurnDispatcher {
        TurnDispatcher {
            work: |repo| {
                git(repo, &["add", "-A"]);
                git(repo, &["commit", "--quiet", "-m", "tidy"]);
            },
            reply,
        }
    }

    /// `repo_with_a_remote` after a night whose turn asked to hold: two
    /// commits only here (kage's of the log, the turn's own) and the request
    /// on record.
    async fn repo_after_a_night_that_asked_to_hold(tmp: &Path, a_name: &str) -> (PathBuf, LoadedAgent) {
        let repo = repo_with_a_remote(tmp);
        std::fs::write(repo.join("memory/new.md"), "new\n").unwrap();
        let a = agent_at(a_name, repo.clone());
        let d = committing_turn("整理好了。\n先不要推：a note quotes something that should stay on this machine");
        let res = run_agent_maintenance(&MaintenanceSpec::default(), &a, &d, &NullAudit, now_tw(), tmp).await;
        assert_eq!(only_here(&repo), "2", "{res:?}");
        assert!(unpushed::load_hold(&repo).is_some(), "the request is on record: {res:?}");
        assert_eq!(git(&repo, &["status", "--porcelain", "--untracked-files=all"]), "", "and is not a new file");
        (repo, a)
    }

    /// Call site: the request to hold outlives the night it was made on. The
    /// next night nothing wakes the agent, so nobody can repeat the request —
    /// kage still does not push, and the report still says why.
    #[tokio::test]
    async fn a_hold_stays_in_force_on_a_night_without_a_turn() {
        let tmp = tempdir().unwrap();
        let (repo, a) = repo_after_a_night_that_asked_to_hold(tmp.path(), "careful-agent").await;
        let first = unpushed::load_hold(&repo).unwrap();
        let d = CountingDispatcher::new();
        let audit = SeenAudit::default();
        let spec = MaintenanceSpec::default();

        let quiet = run_agent_maintenance(&spec, &a, &d, &audit, now_tw() + TimeDelta::hours(24), tmp.path()).await;

        assert_eq!(d.count(), 0, "nothing woke the agent: {quiet:?}");
        assert_eq!(only_here(&repo), "2", "nothing was pushed: {quiet:?}");
        assert!(quiet.problem, "{quiet:?}");
        assert!(quiet.push_note.contains("先不要推") && quiet.push_note.contains("should stay on this machine"), "{quiet:?}");
        assert_eq!(unpushed::load_hold(&repo), Some(first.clone()), "still in force");
        {
            let seen = audit.0.lock().unwrap();
            let event = seen.iter().find(|e| e.data["action"] == "push").expect("the hold is on record");
            assert_eq!(event.data["detail"]["reason"], first.reason.as_str(), "{event:?}");
        }

        // A later tidy repeats it with another reason: still held, and still
        // counted from the first night.
        std::fs::write(repo.join("memory/more.md"), "more\n").unwrap();
        let again = committing_turn("整理好了。\n先不要推：still waiting for an answer");
        let third = run_agent_maintenance(&spec, &a, &again, &NullAudit, now_tw() + TimeDelta::hours(48), tmp.path()).await;
        assert_eq!(only_here(&repo), "3", "nothing was pushed: {third:?}");
        let kept = unpushed::load_hold(&repo).expect("still in force");
        assert_eq!(kept.since, first.since, "{kept:?}");
        assert_eq!(kept.reason, "still waiting for an answer");
        assert!(third.push_note.contains("still waiting for an answer"), "{third:?}");
    }

    /// Call site: while a request to hold is in force the tidy turn is told
    /// when it was made and why. A tidy that says nothing about it leaves it
    /// in force; one that says the commits can go ends it, and kage pushes
    /// what was held.
    #[tokio::test]
    async fn a_hold_ends_only_when_a_turn_says_the_commits_can_go() {
        let tmp = tempdir().unwrap();
        let (repo, a) = repo_after_a_night_that_asked_to_hold(tmp.path(), "relenting-agent").await;
        let held = git(&repo, &["rev-parse", "HEAD"]);
        let on_remote = |repo: &Path| git(repo, &["rev-list", "--count", &format!("@{{u}}..{held}")]);
        std::fs::write(repo.join("memory/more.md"), "more\n").unwrap();
        let d = PromptDispatcher(Default::default());
        let spec = MaintenanceSpec::default();

        let silent = run_agent_maintenance(&spec, &a, &d, &NullAudit, now_tw() + TimeDelta::hours(24), tmp.path()).await;

        {
            let prompts = d.0.lock().unwrap();
            assert_eq!(prompts.len(), 1, "{silent:?}");
            assert!(prompts[0].contains("暫緩推送中"), "{}", prompts[0]);
            assert!(prompts[0].contains("should stay on this machine"), "the reason it gave: {}", prompts[0]);
        }
        assert_eq!(on_remote(&repo), "2", "a turn that says nothing about it does not end it: {silent:?}");
        assert!(unpushed::load_hold(&repo).is_some(), "still in force: {silent:?}");
        assert!(silent.push_note.contains("should stay on this machine"), "{silent:?}");

        std::fs::write(repo.join("memory/again.md"), "again\n").unwrap();
        let go = committing_turn("整理好了。\n可以推了：the answer came and nothing private is left");
        let audit = SeenAudit::default();
        let res = run_agent_maintenance(&spec, &a, &go, &audit, now_tw() + TimeDelta::hours(48), tmp.path()).await;

        assert_eq!(on_remote(&repo), "0", "what was held is on the remote: {res:?}");
        assert_eq!(only_here(&repo), "0", "{res:?}");
        assert_eq!(unpushed::load_hold(&repo), None, "no longer in force");
        assert_eq!(res.push_note, "", "{res:?}");
        let seen = audit.0.lock().unwrap();
        let ended = seen.iter().find(|e| e.data["action"] == "push_hold_ended").expect("on record");
        assert_eq!(ended.data["detail"]["reason"], "the answer came and nothing private is left", "{ended:?}");
    }

    /// A night without a request in force says nothing about one.
    #[tokio::test]
    async fn a_tidy_is_not_told_of_a_hold_when_none_is_in_force() {
        let tmp = tempdir().unwrap();
        let repo = repo_with_a_remote(tmp.path());
        std::fs::write(repo.join("memory/new.md"), "new\n").unwrap();
        let a = agent_at("plain-agent", repo);
        let d = PromptDispatcher(Default::default());

        run_agent_maintenance(&MaintenanceSpec::default(), &a, &d, &NullAudit, now_tw(), tmp.path()).await;

        let prompts = d.0.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(!prompts[0].contains("暫緩推送中"), "{}", prompts[0]);
    }

    /// Call site: once the held commits are on the remote (someone pushed them
    /// by hand) nothing is left to hold back. The request ends, and what kage
    /// commits that same night — its own record of the day — is pushed as
    /// usual instead of being held in its turn.
    #[tokio::test]
    async fn a_hold_ends_once_nothing_is_left_to_push() {
        let tmp = tempdir().unwrap();
        let (repo, a) = repo_after_a_night_that_asked_to_hold(tmp.path(), "pushed-by-hand").await;
        git(&repo, &["push", "--quiet"]);
        // The day's record grew, with nothing in it that wakes the agent.
        std::fs::write(repo.join("memory/conversation-log.jsonl"), "{}\n{}\n{}\n").unwrap();
        let d = CountingDispatcher::new();
        let spec = MaintenanceSpec::default();

        let res = run_agent_maintenance(&spec, &a, &d, &NullAudit, now_tw() + TimeDelta::hours(24), tmp.path()).await;

        assert_eq!(d.count(), 0);
        assert_eq!(unpushed::load_hold(&repo), None, "no longer in force");
        assert_eq!(only_here(&repo), "0", "kage's commit of the record went out: {res:?}");
        assert_eq!(res.push_note, "", "{res:?}");
    }

    /// Call site: with no remote to compare with, nothing says the held
    /// commits went anywhere. The request stays in force.
    #[tokio::test]
    async fn a_hold_is_kept_while_there_is_no_remote_to_compare_with() {
        let tmp = tempdir().unwrap();
        let (repo, a) = repo_after_a_night_that_asked_to_hold(tmp.path(), "remote-removed").await;
        git(&repo, &["remote", "remove", "origin"]);
        let d = CountingDispatcher::new();

        let res =
            run_agent_maintenance(&MaintenanceSpec::default(), &a, &d, &NullAudit, now_tw() + TimeDelta::hours(24), tmp.path())
                .await;

        assert_eq!(d.count(), 0);
        assert!(unpushed::load_hold(&repo).is_some(), "still in force: {res:?}");
    }

    /// Call site: the turn pushed what it had committed, left a file
    /// uncommitted and asked to hold. kage commits that file after looking at
    /// the remote; the request covers it on the following nights.
    #[tokio::test]
    async fn a_hold_covers_what_kage_commits_after_the_turn() {
        let tmp = tempdir().unwrap();
        let repo = repo_with_a_remote(tmp.path());
        std::fs::write(repo.join("memory/new.md"), "new\n").unwrap();
        let a = agent_at("leaves-a-file", repo.clone());
        let d = TurnDispatcher {
            work: |repo| {
                git(repo, &["push", "--quiet"]);
            },
            reply: "整理好了。\n先不要推：the new note should stay on this machine",
        };
        let spec = MaintenanceSpec::default();

        let res = run_agent_maintenance(&spec, &a, &d, &NullAudit, now_tw(), tmp.path()).await;
        assert_eq!(only_here(&repo), "1", "kage committed the file the turn left: {res:?}");
        assert!(unpushed::load_hold(&repo).is_some(), "the request is in force: {res:?}");
        assert!(res.problem && res.push_note.contains("should stay on this machine"), "and in tonight's report: {res:?}");

        let quiet = CountingDispatcher::new();
        let next = run_agent_maintenance(&spec, &a, &quiet, &NullAudit, now_tw() + TimeDelta::hours(24), tmp.path()).await;
        assert_eq!(quiet.count(), 0);
        assert_eq!(only_here(&repo), "1", "and is not pushed the night after: {next:?}");
        assert!(next.push_note.contains("should stay on this machine"), "{next:?}");
    }

    /// Call site: a request made with one branch checked out is about that
    /// branch. Another branch being in step with the remote on a quiet night
    /// does not end it.
    #[tokio::test]
    async fn another_branch_in_step_does_not_end_a_hold() {
        let tmp = tempdir().unwrap();
        let (repo, a) = repo_after_a_night_that_asked_to_hold(tmp.path(), "two-branches").await;
        let held_on = git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]);
        git(&repo, &["checkout", "--quiet", "-b", "topic", "@{u}"]);
        git(&repo, &["push", "--quiet", "-u", "origin", "topic"]);
        let d = CountingDispatcher::new();
        let spec = MaintenanceSpec::default();

        let on_topic = run_agent_maintenance(&spec, &a, &d, &NullAudit, now_tw() + TimeDelta::hours(24), tmp.path()).await;
        assert_eq!(only_here(&repo), "0", "the branch checked out is in step: {on_topic:?}");
        assert!(unpushed::load_hold(&repo).is_some(), "still in force: {on_topic:?}");

        git(&repo, &["checkout", "--quiet", &held_on]);
        let back = run_agent_maintenance(&spec, &a, &d, &NullAudit, now_tw() + TimeDelta::hours(48), tmp.path()).await;
        assert_eq!(d.count(), 0);
        assert_eq!(only_here(&repo), "2", "what was held is still only here: {back:?}");
        assert!(back.push_note.contains("should stay on this machine"), "{back:?}");
    }

    /// `repo_with_a_remote` on a night when only the stray-word check has
    /// something to ask, with a request to hold on record from the night
    /// before.
    fn repo_with_stray_words_and_a_hold(tmp: &Path) -> (PathBuf, unpushed::Hold) {
        let repo = repo_with_a_remote(tmp);
        let row = serde_json::json!({
            "ts": "2026-11-01T03:00:00+08:00", "role": "agent",
            "text": "count 檢查。".repeat(5), "superseded_text": "count 先查。",
            "stray_removed": 12,
        });
        // Said long before the first night's reach: not a conversation owed a tidy.
        let user = serde_json::json!({
            "ts": "2026-11-01T03:00:01+08:00", "role": "user",
            "text": "count 保留。".repeat(100),
        });
        std::fs::write(repo.join("memory/conversation-log.jsonl"), format!("{row}\n{user}\n")).unwrap();
        let hold = unpushed::Hold { since: Utc::now() - TimeDelta::hours(24), reason: "waiting for an answer".into(), branch: None };
        unpushed::store_hold(&repo, Some(&hold)).unwrap();
        (repo, hold)
    }

    /// Call site: a turn that is not the tidy (only the stray-word check) is
    /// not told about the request, and its reply does not end it.
    #[tokio::test]
    async fn a_turn_that_is_not_the_tidy_does_not_end_a_hold() {
        let tmp = tempdir().unwrap();
        let (repo, hold) = repo_with_stray_words_and_a_hold(tmp.path());
        let a = agent_at("stray-test", repo.clone());
        let d = PromptDispatcher(Default::default());
        let spec = MaintenanceSpec::default();

        let res = run_agent_maintenance(&spec, &a, &d, &NullAudit, now_tw(), tmp.path()).await;

        let prompts = d.0.lock().unwrap();
        assert_eq!(prompts.len(), 1, "the stray-word check ran: {res:?}");
        assert!(!prompts[0].contains("暫緩推送中"), "it was not told: {}", prompts[0]);
        assert_eq!(only_here(&repo), "1", "kage's commit of the log stays here: {res:?}");
        assert_eq!(unpushed::load_hold(&repo), Some(hold), "still in force");
        assert!(res.push_note.contains("waiting for an answer"), "{res:?}");
    }

    /// Call site: the same turn cannot end the request either, whatever its
    /// reply says: it was never told one is in force.
    #[tokio::test]
    async fn a_turn_that_is_not_the_tidy_cannot_end_a_hold_by_saying_so() {
        let tmp = tempdir().unwrap();
        let (repo, hold) = repo_with_stray_words_and_a_hold(tmp.path());
        let a = agent_at("stray-test", repo.clone());
        let d = TurnDispatcher { work: |_| {}, reply: "看過了。\n可以推了：nothing here looks private" };

        let res = run_agent_maintenance(&MaintenanceSpec::default(), &a, &d, &NullAudit, now_tw(), tmp.path()).await;

        assert!(res.wake_note.contains("怪字檢查"), "only the stray-word check ran: {res:?}");
        assert_eq!(only_here(&repo), "1", "nothing was pushed: {res:?}");
        assert_eq!(unpushed::load_hold(&repo), Some(hold), "still in force");
    }

    /// Call site: on a night skipped because the agent is mid-conversation,
    /// a request to hold made earlier is still what the report says.
    #[tokio::test]
    async fn a_hold_is_listed_on_a_night_skipped_as_busy() {
        let tmp = tempdir().unwrap();
        let (repo, a) = repo_after_a_night_that_asked_to_hold(tmp.path(), "busy-holding-agent").await;
        let d = CountingDispatcher::new();

        let _turn = crate::bot::agent_turn::try_acquire(&a.handle).unwrap();
        let skipped =
            run_agent_maintenance(&MaintenanceSpec::default(), &a, &d, &NullAudit, now_tw() + TimeDelta::hours(24), tmp.path())
                .await;

        assert!(skipped.wake_note.contains("略過"), "{skipped:?}");
        assert_eq!(only_here(&repo), "2", "{skipped:?}");
        assert!(skipped.problem, "{skipped:?}");
        assert!(skipped.push_note.contains("先不要推") && skipped.push_note.contains("should stay on this machine"), "{skipped:?}");
        assert!(unpushed::load_hold(&repo).is_some());
    }

    /// With remote syncing switched off, kage does not push either.
    #[tokio::test]
    async fn with_sync_off_kage_does_not_push() {
        let tmp = tempdir().unwrap();
        let repo = repo_with_a_remote(tmp.path());
        let a = agent_at("offline-agent", repo.clone());
        let d = CountingDispatcher::new();

        let res = run_agent_maintenance(&quiet_spec(), &a, &d, &NullAudit, now_tw(), tmp.path()).await;

        assert_eq!(only_here(&repo), "1", "the log commit stays here: {res:?}");
        assert!(res.push_note.contains("1 筆") && !res.problem, "{res:?}");
    }

    #[tokio::test]
    async fn old_unpushed_commits_are_reported_every_night_until_they_are_pushed() {
        let tmp = tempdir().unwrap();
        let repo = repo_with_a_remote(tmp.path());
        refuse_pushes(&repo);
        commit_nine_days_ago(&repo);
        let a = agent_at("stuck-agent", repo.clone());
        let d = CountingDispatcher::new();

        for night in 1..=2 {
            let (clean, sent) = sent_reports(ReportMode::OnProblem, &a, &d, tmp.path(), None).await;
            assert!(!clean && sent.len() == 1, "night {night}");
            assert!(
                sent[0].contains("⚠ stuck-agent") && sent[0].contains("最舊的一筆是 9 天前"),
                "night {night}: {}",
                sent[0]
            );
        }
        assert_eq!(d.count(), 0, "listed without waking anyone");

        // The remote accepts pushes again: kage sends them on the next run.
        std::fs::remove_file(repo.join(".git/hooks/pre-push")).unwrap();
        let (clean, sent) = sent_reports(ReportMode::OnProblem, &a, &d, tmp.path(), None).await;
        assert!(clean && sent.is_empty(), "pushed, so nothing is left to say: {sent:?}");
        assert_eq!(only_here(&repo), "0");
        assert_eq!(d.count(), 0, "and still without waking anyone");
    }

    /// On a night without a turn, the commit kage made of its own records is
    /// pushed by kage; nothing is left to list.
    #[tokio::test]
    async fn commits_kage_made_tonight_are_pushed_the_same_night() {
        let tmp = tempdir().unwrap();
        let repo = repo_with_a_remote(tmp.path());
        let a = agent_at("quiet-agent", repo.clone());
        let d = CountingDispatcher::new();

        let (clean, sent) = sent_reports(ReportMode::Always, &a, &d, tmp.path(), None).await;

        assert!(clean);
        assert!(sent[0].contains("完成：1 正常") && !sent[0].contains('⚠'), "{}", sent[0]);
        assert!(!sent[0].contains("・推送："), "{}", sent[0]);
        assert_eq!(only_here(&repo), "0", "the log commit is on the remote");
        assert_eq!(d.count(), 0);
    }

    /// The turn pushed everything it had. A file it left behind is committed by
    /// kage afterwards and waits for the next night's push.
    #[tokio::test]
    async fn a_leftover_committed_after_the_push_does_not_blame_the_turn() {
        let tmp = tempdir().unwrap();
        let repo = repo_with_a_remote(tmp.path());
        std::fs::write(repo.join("memory/new.md"), "new\n").unwrap();
        let a = agent_at("pushes-agent", repo.clone());
        let d = TurnDispatcher {
            work: |repo| {
                git(repo, &["add", "-A"]);
                git(repo, &["commit", "--quiet", "-m", "tidy"]);
                git(repo, &["push", "--quiet"]);
                std::fs::write(repo.join("memory/left.md"), "left\n").unwrap();
            },
            reply: "都推上去了",
        };

        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;

        assert_eq!(git(&repo, &["rev-list", "--count", "@{u}..HEAD"]), "1", "kage committed it");
        assert_eq!(res.push_note, "", "{res:?}");
        assert!(!res.problem, "{res:?}");
    }

    /// A turn woken only for the stray-word check is not told to push, so
    /// fresh commits are not its fault.
    #[tokio::test]
    async fn a_turn_that_was_not_told_to_push_is_not_blamed() {
        let tmp = tempdir().unwrap();
        let repo = repo_with_a_remote(tmp.path());
        let row = serde_json::json!({
            "ts": "2026-11-01T03:00:00+08:00", "role": "agent",
            "text": "count 檢查。".repeat(5), "superseded_text": "count 先查。",
        });
        std::fs::write(repo.join("memory/conversation-log.jsonl"), format!("{row}\n")).unwrap();
        let a = agent_at("stray-only", repo);
        let d = PromptDispatcher(Default::default());

        let res = run_agent_maintenance(&quiet_spec(), &a, &d, &NullAudit, now_tw(), tmp.path()).await;

        let prompts = d.0.lock().unwrap();
        assert_eq!(prompts.len(), 1, "{res:?}");
        assert!(!prompts[0].contains(unpushed::REASON_LABEL), "{}", prompts[0]);
        assert!(res.push_note.contains("沒有整理回合負責推送") && !res.problem, "{res:?}");
    }

    /// The prompt asks for a push to `origin`. With only another remote, the
    /// turn did what it was told; the commits count as stuck once they age.
    #[tokio::test]
    async fn a_turn_is_not_blamed_for_a_remote_it_was_not_told_to_push_to() {
        let tmp = tempdir().unwrap();
        let repo = repo_with_a_remote(tmp.path());
        git(&repo, &["remote", "rename", "origin", "backup"]);
        std::fs::write(repo.join("memory/new.md"), "new\n").unwrap();
        let a = agent_at("other-remote", repo.clone());
        let d = CountingDispatcher::new();

        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;

        assert_eq!(d.count(), 1);
        assert!(!res.push_note.is_empty() && !res.problem, "{res:?}");

        commit_nine_days_ago(&repo);
        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &NullAudit, now_tw()).await;
        assert!(res.problem && res.push_note.contains("9 天"), "{res:?}");
    }

    #[tokio::test]
    async fn an_agent_busy_with_a_turn_still_gets_its_stuck_commits_listed() {
        let tmp = tempdir().unwrap();
        let repo = repo_with_a_remote(tmp.path());
        commit_nine_days_ago(&repo);
        let a = agent_at("busy-agent", repo);
        let d = CountingDispatcher::new();
        let _turn = crate::bot::agent_turn::try_acquire(&a.handle).unwrap();
        let audit = SeenAudit::default();

        let res = run_maintenance_fixture(&quiet_spec(), &a, &d, &audit, now_tw()).await;

        assert!(res.wake_note.contains("略過"), "{res:?}");
        assert!(res.problem && res.push_note.contains("9 天"), "{res:?}");
        let seen = audit.0.lock().unwrap();
        let event = seen.iter().find(|e| e.data["action"] == "unpushed_commits").expect("on record");
        assert!(matches!(event.event_type, EventType::Anomaly), "{event:?}");
        assert_eq!(event.data["detail"]["counts"]["ahead"], 1, "{event:?}");
    }

    #[test]
    fn the_prompt_asks_for_the_reason_in_the_form_the_report_reads() {
        let prompt = build_maintenance_prompt("agent", &[], &[]);
        assert!(prompt.contains(&format!("「{}：」", unpushed::REASON_LABEL)), "{prompt}");
        assert!(prompt.contains(&format!("「{}：」", unpushed::HOLD_LABEL)), "{prompt}");
        assert!(prompt.contains(&format!("「{}：」", unpushed::RELEASE_LABEL)), "{prompt}");
    }

    /// Both sides have commits the other lacks. That is the reason to give,
    /// also when the work tree happens to be dirty.
    #[tokio::test]
    async fn a_diverged_branch_is_named_as_the_reason_the_sync_failed() {
        let tmp = tempdir().unwrap();
        let repo = repo_with_a_remote(tmp.path());
        git(tmp.path(), &["clone", "--quiet", "remote.git", "other"]);
        let other = tmp.path().join("other");
        git(&other, &["config", "user.name", "Test Runner"]);
        git(&other, &["config", "user.email", "runner@example.invalid"]);
        git(&other, &["config", "commit.gpgsign", "false"]);
        git(&other, &["config", "core.hooksPath", "/dev/null"]);
        git(&other, &["commit", "--quiet", "--allow-empty", "-m", "elsewhere"]);
        git(&other, &["push", "--quiet"]);

        let behind = git_sync(&repo).await;
        assert!(behind.problem && behind.note.contains("工作區有未提交變更"), "{}", behind.note);

        git(&repo, &["commit", "--quiet", "--allow-empty", "-m", "local"]);
        let head = git(&repo, &["rev-parse", "HEAD"]);
        let diverged = git_sync(&repo).await;
        assert!(diverged.problem, "{}", diverged.note);
        assert!(
            diverged.note.contains("分岔") && diverged.note.contains("遠端多 1 筆、本機多 1 筆"),
            "{}",
            diverged.note
        );
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]), head, "reported, not resolved");
    }

    #[tokio::test]
    async fn a_pending_mirror_review_heads_the_report_with_its_nights() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("source");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("review.md"), "source\n").unwrap();
        let repo = tmp.path().join("repo");
        repo_with_a_new_log_line(&repo);
        std::fs::create_dir(repo.join("ai-auto-memory")).unwrap();
        std::fs::write(repo.join("ai-auto-memory/review.md"), "local edit\n").unwrap();
        let a = agent_at("mirror-target", repo);
        let last_night = now_tw().date_naive() - TimeDelta::days(1);
        let agents = std::slice::from_ref(&a);
        mirror_assistant_memory(
            &MaintenanceSpec::default(), agents, &NullAudit, Some("mirror-target"), tmp.path(), &src, last_night,
        )
        .await
        .unwrap();

        let d = CountingDispatcher::new();
        let (_, sent) = sent_reports(ReportMode::OnProblem, &a, &d, tmp.path(), Some(&src)).await;

        assert_eq!(sent.len(), 1, "a pending review alone must send the report");
        let first = sent[0].lines().next().unwrap();
        assert!(first.starts_with('⚠') && first.contains("review.md（連續 2 晚）"), "{}", sent[0]);
        assert!(sent[0].contains("🌙 夜間記憶維護完成"), "{}", sent[0]);
    }

    // --- woken by the day's conversation ------------------------------------
    //
    // The gap these guard: an agent that commits as it goes ends every day
    // with a clean tree, so the nightly tidy never woke it — and nobody read
    // that day's conversation back into the memory layers.

    /// A repository whose tree is clean and whose log holds `rows`, committed.
    fn clean_repo_with_log(dir: &Path, rows: &[String]) {
        repo_with_a_new_log_line(dir);
        std::fs::write(dir.join("memory/conversation-log.jsonl"), rows.concat()).unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "--quiet", "-m", "log"]);
        assert_eq!(git(dir, &["status", "--porcelain"]), "");
    }

    fn log_row(role: &str, at: DateTime<Utc>) -> String {
        format!("{}\n", serde_json::json!({ "ts": at.to_rfc3339(), "role": role, "text": "hello" }))
    }

    fn add_log_row(dir: &Path, row: &str) {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join("memory/conversation-log.jsonl"))
            .unwrap();
        f.write_all(row.as_bytes()).unwrap();
    }

    /// A dispatcher whose turn always fails.
    struct FailingTurn;
    #[async_trait::async_trait]
    impl AgentDispatcher for FailingTurn {
        async fn dispatch(&self, _a: &LoadedAgent, _r: &str, _t: &str) -> Result<AgentResponse, DispatchError> {
            Err(DispatchError::Timeout("turn failed".into()))
        }
    }

    #[test]
    fn only_a_persons_message_counts_as_spoken() {
        let dir = tempdir().unwrap();
        let log = dir.path().join("log.jsonl");
        assert_eq!(newest_spoken_at(&log), None, "no log");
        let early = Utc::now() - TimeDelta::hours(5);
        let late = Utc::now() - TimeDelta::hours(1);
        std::fs::write(
            &log,
            [log_row("user", early), log_row("agent", late), "not json\n".to_string(), "{}\n".to_string()].concat(),
        )
        .unwrap();
        let got = newest_spoken_at(&log).expect("one spoken row");
        assert_eq!(got.timestamp_micros(), early.timestamp_micros(), "the agent's later row does not count");
        std::fs::write(&log, log_row("agent", late)).unwrap();
        assert_eq!(newest_spoken_at(&log), None, "replies and scheduled turns alone are not conversation");
    }

    #[test]
    fn talk_counts_only_after_the_point_the_record_holds() {
        let now = Utc::now();
        let hours = |h| now - TimeDelta::hours(h);
        let tidied = TidyRecord { tidied_through: hours(2), owed: None };
        assert_eq!(owed_talk(&tidied, None), None);
        assert_eq!(owed_talk(&tidied, Some(hours(1))), Some(hours(1)));
        assert_eq!(owed_talk(&tidied, Some(hours(2))), None, "already covered");
        assert_eq!(owed_talk(&tidied, Some(hours(3))), None);
        // A record started tonight reaches back one day, no further.
        let first = TidyRecord::starting(now);
        assert_eq!(owed_talk(&first, Some(hours(23))), Some(hours(23)));
        assert_eq!(owed_talk(&first, Some(hours(25))), None);
    }

    #[test]
    fn the_tidy_record_lives_in_the_repo_and_moves_with_it() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("before");
        std::fs::create_dir(&repo).unwrap();
        assert_eq!(load_tidy_record(&repo), None);
        let record = TidyRecord { tidied_through: Utc::now(), owed: Some(Utc::now()) };
        save_tidy_record(&repo, &record).unwrap();
        assert_eq!(load_tidy_record(&repo), Some(record));
        assert!(repo_files::is_scratch(repo_files::TIDY_RECORD.rel), "never committed, never a change");

        // The agent's folder is renamed: the record is where the repo is.
        let moved = dir.path().join("after");
        std::fs::rename(&repo, &moved).unwrap();
        assert_eq!(load_tidy_record(&moved), Some(record));

        let path = repo_files::TIDY_RECORD.path(&moved);
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(load_tidy_record(&moved), None, "unreadable = none yet");

        // A link put in its place is neither read nor written through.
        let elsewhere = dir.path().join("elsewhere.json");
        std::fs::write(&elsewhere, serde_json::to_string(&record).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        assert_eq!(load_tidy_record(&moved), None);
        let newer = TidyRecord { tidied_through: record.tidied_through, owed: None };
        save_tidy_record(&moved, &newer).unwrap();
        assert_eq!(load_tidy_record(&moved), Some(newer));
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), serde_json::to_string(&record).unwrap());
    }

    #[test]
    fn what_is_owed_outlives_the_row_that_caused_it() {
        let now = Utc::now();
        let hours = |h| now - TimeDelta::hours(h);
        // Already owed: it stays owed when the row is no longer in the live
        // log, and whatever its age.
        let owing = TidyRecord { tidied_through: hours(60), owed: Some(hours(27)) };
        assert_eq!(owed_talk(&owing, Some(hours(27))), Some(hours(27)));
        assert_eq!(owed_talk(&owing, None), Some(hours(27)));
        // Something newer was said since: that is what is owed now.
        assert_eq!(owed_talk(&owing, Some(hours(1))), Some(hours(1)));
    }

    /// The first run's one-day reach is fixed when the record is started, on
    /// every path: a later message is owed however many nights go by before
    /// the next run, also when the first night had nothing to wake for.
    #[tokio::test]
    async fn the_first_nights_reach_does_not_slide_forward() {
        let dir = tempdir().unwrap();
        let data = tempdir().unwrap();
        let repo = dir.path();
        clean_repo_with_log(repo, &[]);
        let a = agent_at("first-night-agent", repo.to_path_buf());
        let d = CountingDispatcher::new();
        let first_night = now_tw();

        let quiet = run_agent_maintenance(&quiet_spec(), &a, &d, &NullAudit, first_night, data.path()).await;
        assert!(quiet.wake_note.contains(CLEAN_TREE_REASON), "{quiet:?}");
        assert!(load_tidy_record(repo).is_some(), "the record starts on the first run");
        assert_eq!(git(repo, &["status", "--porcelain", "--untracked-files=all"]), "", "and is not a change");

        // Somebody speaks ten hours later; the next nightly run only happens
        // two nights after the first, when the message is 38 hours old.
        add_log_row(repo, &log_row("user", Utc::now() + TimeDelta::hours(10)));
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "--quiet", "-m", "log"]);
        let later = run_agent_maintenance(&quiet_spec(), &a, &d, &NullAudit, first_night + TimeDelta::hours(48), data.path()).await;
        assert!(later.wake_note.contains("已喚醒"), "{later:?}");
        assert_eq!(d.count(), 1);
    }

    /// The wake step itself: a clean tree plus new conversation is a tidy
    /// turn, told why it was woken; a clean tree alone still is not.
    #[tokio::test]
    async fn new_talk_on_a_clean_tree_sends_the_tidy_prompt() {
        let d = PromptDispatcher(Default::default());
        let a = agent_at("talk-agent", PathBuf::from("/tmp"));
        let spec = MaintenanceSpec::default();
        let note = new_talk_note(Utc::now());
        let step = wake_if_dirty(&spec, &a, "", &d, &[], None, Some(&note), None).await;
        assert!(matches!(step, WakeStep::Dispatched { .. }), "{step:?}");
        let sent = d.0.lock().unwrap().pop().expect("dispatched");
        assert!(sent.contains("夜間記憶維護"), "the tidy prompt, not a bare note: {sent}");
        assert!(sent.contains("上次整理之後有新的對話"), "{sent}");
        assert!(!sent.contains("這次叫醒你的檔"), "no files woke it: {sent}");

        let step = wake_if_dirty(&spec, &a, "", &d, &[], None, None, None).await;
        assert!(matches!(step, WakeStep::Skipped(CLEAN_TREE_REASON)), "{step:?}");
        assert!(d.0.lock().unwrap().is_empty());
    }

    /// Files and an owed conversation on the same night: the turn is told
    /// about both, since completing it clears what is owed.
    #[tokio::test]
    async fn a_tidy_woken_by_files_is_still_told_to_read_the_talk_back() {
        let d = PromptDispatcher(Default::default());
        let a = agent_at("both-prompt-agent", PathBuf::from("/tmp"));
        let note = new_talk_note(Utc::now());
        let step =
            wake_if_dirty(&MaintenanceSpec::default(), &a, " M TLDR.md\n", &d, &[], None, Some(&note), None).await;
        assert!(matches!(step, WakeStep::Dispatched { .. }), "{step:?}");
        let sent = d.0.lock().unwrap().pop().expect("dispatched");
        assert!(sent.contains("這次叫醒你的檔") && sent.contains("TLDR.md"), "{sent}");
        assert!(sent.contains("上次整理之後有新的對話") && sent.contains("請重讀"), "{sent}");
    }

    /// A tidy woken by conversation alone is still a tidy: its structure line
    /// is read like any other.
    #[tokio::test]
    async fn a_talk_only_tidy_keeps_its_structure_note() {
        let d = TurnDispatcher { work: |_| {}, reply: "done\n結構調整：merged x into y" };
        let a = agent_at("talk-note-agent", PathBuf::from("/tmp"));
        let step = wake_if_dirty(&MaintenanceSpec::default(), &a, "", &d, &[], None, Some("note"), None).await;
        assert!(
            matches!(&step, WakeStep::Dispatched { structure_note: Some(n), .. } if n == "merged x into y"),
            "{step:?}"
        );
    }

    /// Call site: the nightly run wakes an agent whose tree is clean when
    /// somebody spoke since the last tidy, once — the next night, with nothing
    /// new said, it sleeps again.
    #[tokio::test]
    async fn a_clean_tree_with_new_talk_is_woken_once() {
        let dir = tempdir().unwrap();
        let data = tempdir().unwrap();
        let repo = dir.path();
        let spoke = Utc::now() - TimeDelta::hours(3);
        clean_repo_with_log(repo, &[log_row("user", spoke), log_row("agent", spoke)]);
        let d = PromptDispatcher(Default::default());
        let a = agent_at("talk-run-agent", repo.to_path_buf());

        let first = run_agent_maintenance(&quiet_spec(), &a, &d, &NullAudit, now_tw(), data.path()).await;
        assert!(first.wake_note.contains("已喚醒"), "{first:?}");
        assert!(first.wake_note.contains("新的對話"), "the reason is named: {first:?}");
        assert!(first.tidy_note.contains("重複段落"), "a tidy is measured like any other: {first:?}");
        assert!(!first.problem, "{first:?}");
        {
            let prompts = d.0.lock().unwrap();
            assert_eq!(prompts.len(), 1, "{prompts:?}");
            assert!(prompts[0].contains("上次整理之後有新的對話"), "{}", prompts[0]);
        }

        let second = run_agent_maintenance(&quiet_spec(), &a, &d, &NullAudit, now_tw(), data.path()).await;
        assert!(second.wake_note.contains(CLEAN_TREE_REASON), "{second:?}");
        assert_eq!(d.0.lock().unwrap().len(), 1, "nothing new was said");

        // Somebody speaks again: woken again.
        add_log_row(repo, &log_row("user", Utc::now()));
        let third = run_agent_maintenance(&quiet_spec(), &a, &d, &NullAudit, now_tw(), data.path()).await;
        assert!(third.wake_note.contains("已喚醒"), "{third:?}");
        assert_eq!(d.0.lock().unwrap().len(), 2);
    }

    /// A day with no conversation and a clean tree stays asleep, and so does
    /// a day on which only scheduled turns ran.
    #[tokio::test]
    async fn a_clean_tree_without_talk_is_not_woken() {
        for rows in [vec![], vec![log_row("agent", Utc::now() - TimeDelta::hours(2))], vec![log_row("user", Utc::now() - TimeDelta::hours(30))]] {
            let dir = tempdir().unwrap();
            let data = tempdir().unwrap();
            clean_repo_with_log(dir.path(), &rows);
            let d = CountingDispatcher::new();
            let a = agent_at("quiet-day-agent", dir.path().to_path_buf());
            let res = run_agent_maintenance(&quiet_spec(), &a, &d, &NullAudit, now_tw(), data.path()).await;
            assert!(res.wake_note.contains(CLEAN_TREE_REASON), "{rows:?} / {res:?}");
            assert_eq!(d.count(), 0, "{rows:?}");
        }
    }

    /// A tidy that failed did not cover the conversation: the next night,
    /// with nothing new said, the agent is woken for it again.
    #[tokio::test]
    async fn a_failed_tidy_is_owed_the_next_night() {
        let dir = tempdir().unwrap();
        let data = tempdir().unwrap();
        let repo = dir.path();
        clean_repo_with_log(repo, &[log_row("user", Utc::now() - TimeDelta::hours(3))]);
        let a = agent_at("owed-agent", repo.to_path_buf());

        let failed = run_agent_maintenance(&quiet_spec(), &a, &FailingTurn, &NullAudit, now_tw(), data.path()).await;
        assert!(failed.problem, "{failed:?}");
        let record = load_tidy_record(repo).expect("on record");
        assert!(record.owed.is_some_and(|owed| owed > record.tidied_through), "a failed turn covered nothing: {record:?}");

        // A day later the message is older than the first night's window; it
        // is woken for all the same, because it is on record as owed.
        let d = CountingDispatcher::new();
        let next_night = now_tw() + TimeDelta::hours(24);
        let retry = run_agent_maintenance(&quiet_spec(), &a, &d, &NullAudit, next_night, data.path()).await;
        assert!(retry.wake_note.contains("已喚醒"), "{retry:?}");
        assert_eq!(d.count(), 1);
        let covered = load_tidy_record(repo).expect("on record");
        assert!(covered.owed.is_none() && Some(covered.tidied_through) == record.owed, "{covered:?}");

        let after = run_agent_maintenance(&quiet_spec(), &a, &d, &NullAudit, next_night + TimeDelta::hours(24), data.path()).await;
        assert!(after.wake_note.contains(CLEAN_TREE_REASON), "made up for once, not every night: {after:?}");
        assert_eq!(d.count(), 1);
    }

    /// The night's rotation can move the person's message out of the live
    /// log before the turn runs. When that turn fails, the conversation is
    /// still owed the next night, and the prompt points at the archive.
    #[tokio::test]
    async fn talk_rotated_away_before_a_failed_tidy_is_still_owed() {
        let dir = tempdir().unwrap();
        let data = tempdir().unwrap();
        let repo = dir.path();
        let spoke = Utc::now() - TimeDelta::hours(3);
        let mut rows = vec![log_row("user", spoke)];
        // Enough later rows of the agent's own to push the log over the
        // rotation threshold and the message out of the kept tail.
        rows.extend((0..40).map(|_| log_row("agent", spoke)));
        clean_repo_with_log(repo, &rows);
        let mut spec = quiet_spec();
        spec.log_rotate_kb = 1;
        spec.log_keep_tail_lines = 2;
        let a = agent_at("rotated-agent", repo.to_path_buf());

        let failed = run_agent_maintenance(&spec, &a, &FailingTurn, &NullAudit, now_tw(), data.path()).await;
        assert!(failed.rotate_note.contains("移 39 行"), "{failed:?}");
        assert_eq!(newest_spoken_at(&repo.join("memory/conversation-log.jsonl")), None, "the message left the live log");

        let d = PromptDispatcher(Default::default());
        let retry = run_agent_maintenance(&spec, &a, &d, &NullAudit, now_tw() + TimeDelta::hours(24), data.path()).await;
        assert!(retry.wake_note.contains("已喚醒"), "{retry:?}");
        let prompts = d.0.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("上次整理之後有新的對話"), "{}", prompts[0]);
        assert!(prompts[0].contains("conversation-log-"), "the archive it moved to is named: {}", prompts[0]);
    }

    /// Call order: the conversation is on record as owed before rotation can
    /// move its row out of the live log. A run cut short after rotation (the
    /// service restarted while a later step was waiting) would otherwise
    /// leave neither the row where the next night reads nor a record of it.
    #[test]
    fn what_is_owed_is_on_record_before_rotation() {
        let src = include_str!("maintenance.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let run = &body[body.find("async fn run_agent_maintenance(").expect("run")..];
        let record = ["record_owed", "_talk(&repo, newest_spoken_at(&log_path)"].concat();
        let rotate = ["match rotate_conversation", "_log("].concat();
        let recorded = run.find(&record).expect("the nightly run records what is owed, read from the live log");
        let rotated = run.find(&rotate).expect("the nightly run rotates the log");
        assert!(recorded < rotated, "recorded only after rotation");
    }

    /// What is owed follows the agent when it is renamed (its folder moves and
    /// its name changes) between the failed night and the next one.
    #[tokio::test]
    async fn what_is_owed_follows_a_renamed_agent() {
        let dir = tempdir().unwrap();
        let data = tempdir().unwrap();
        let before = dir.path().join("before");
        std::fs::create_dir(&before).unwrap();
        clean_repo_with_log(&before, &[log_row("user", Utc::now() - TimeDelta::hours(3))]);
        let a = agent_at("old-name", before.clone());
        let failed = run_agent_maintenance(&quiet_spec(), &a, &FailingTurn, &NullAudit, now_tw(), data.path()).await;
        assert!(failed.problem, "{failed:?}");

        let after = dir.path().join("after");
        std::fs::rename(&before, &after).unwrap();
        let a = agent_at("new-name", after);
        let d = CountingDispatcher::new();
        let next = run_agent_maintenance(&quiet_spec(), &a, &d, &NullAudit, now_tw() + TimeDelta::hours(24), data.path()).await;
        assert!(next.wake_note.contains("已喚醒"), "{next:?}");
        assert_eq!(d.count(), 1);
    }

    /// A night skipped because the agent was mid-conversation still puts the
    /// conversation on record: it is made up for on a later night, however
    /// old the message is by then.
    #[tokio::test]
    async fn talk_on_a_night_skipped_as_busy_is_owed_later() {
        let dir = tempdir().unwrap();
        let data = tempdir().unwrap();
        let repo = dir.path();
        clean_repo_with_log(repo, &[log_row("user", Utc::now() - TimeDelta::hours(3))]);
        let a = agent_at("busy-talk-agent", repo.to_path_buf());
        let d = CountingDispatcher::new();
        {
            let _turn = crate::bot::agent_turn::try_acquire(&a.handle).unwrap();
            let skipped = run_agent_maintenance(&quiet_spec(), &a, &d, &NullAudit, now_tw(), data.path()).await;
            assert!(skipped.wake_note.contains("略過"), "{skipped:?}");
            assert_eq!(d.count(), 0);
            // On record, and not something the turn at work sees as a new file.
            assert!(load_tidy_record(repo).is_some_and(|r| r.owed.is_some()));
            assert_eq!(git(repo, &["status", "--porcelain", "--untracked-files=all"]), "");
        }
        let later = run_agent_maintenance(&quiet_spec(), &a, &d, &NullAudit, now_tw() + TimeDelta::hours(24), data.path()).await;
        assert!(later.wake_note.contains("已喚醒"), "{later:?}");
        assert_eq!(d.count(), 1);
    }

    /// A tidy woken by files covers the day's conversation too: the same
    /// conversation does not wake the agent a second time the night after.
    #[tokio::test]
    async fn a_tidy_woken_by_files_covers_the_talk_as_well() {
        fn commit_all(repo: &Path) {
            git(repo, &["add", "-A"]);
            git(repo, &["commit", "--quiet", "-m", "tidy"]);
        }
        let dir = tempdir().unwrap();
        let data = tempdir().unwrap();
        let repo = dir.path();
        clean_repo_with_log(repo, &[log_row("user", Utc::now() - TimeDelta::hours(3))]);
        std::fs::write(repo.join("memory/today.md"), "a note\n").unwrap();
        /// A turn that commits everything and keeps the prompts it was sent.
        struct CommittingTurn {
            seen: std::sync::Mutex<Vec<String>>,
        }
        #[async_trait::async_trait]
        impl AgentDispatcher for CommittingTurn {
            async fn dispatch(&self, a: &LoadedAgent, _r: &str, t: &str) -> Result<AgentResponse, DispatchError> {
                self.seen.lock().unwrap().push(t.to_string());
                commit_all(&a.handle.repo_path);
                Ok(AgentResponse::text_only("done"))
            }
        }
        let d = CommittingTurn { seen: Default::default() };
        let a = agent_at("both-agent", repo.to_path_buf());

        let first = run_agent_maintenance(&quiet_spec(), &a, &d, &NullAudit, now_tw(), data.path()).await;
        assert!(first.wake_note.contains("today.md"), "{first:?}");
        assert!(d.seen.lock().unwrap()[0].contains("上次整理之後有新的對話"), "told to read it back");
        let second = run_agent_maintenance(&quiet_spec(), &a, &d, &NullAudit, now_tw(), data.path()).await;
        assert!(second.wake_note.contains(CLEAN_TREE_REASON), "{second:?}");
    }

    /// A talk-only tidy is told to push, so what it did not push is reported
    /// against it like any tidy's.
    #[tokio::test]
    async fn a_talk_only_tidy_is_asked_about_its_push() {
        fn commit_a_note(repo: &Path) {
            std::fs::write(repo.join("memory/filed.md"), "filed\n").unwrap();
            git(repo, &["add", "-A"]);
            git(repo, &["commit", "--quiet", "-m", "filed"]);
        }
        let tmp = tempdir().unwrap();
        let data = tempdir().unwrap();
        let repo = repo_with_a_remote(tmp.path());
        std::fs::write(repo.join("memory/conversation-log.jsonl"), log_row("user", Utc::now() - TimeDelta::hours(3))).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "--quiet", "-m", "log"]);
        git(&repo, &["push", "--quiet", "origin", "HEAD"]);
        let d = TurnDispatcher { work: commit_a_note, reply: "done\n未推送原因：the remote refused the push" };
        let a = agent_at("talk-push-agent", repo.clone());

        let res = run_agent_maintenance(&quiet_spec(), &a, &d, &NullAudit, now_tw(), data.path()).await;
        assert!(res.wake_note.contains("已喚醒"), "{res:?}");
        assert!(res.push_note.contains("the remote refused the push"), "{res:?}");
    }

    /// The nightly run hands the day's new messages to the credential check
    /// only when the job asks for it. A marked message gets a line and the
    /// night goes on as usual — the log keeps the message and is committed.
    /// A fixed key shape needs no model, so this runs without one.
    #[tokio::test]
    async fn the_nightly_run_marks_a_credential_in_a_new_message_only_when_asked() {
        let key = ["gh", "p_", &"a1".repeat(18)].concat();
        for asked in [true, false] {
            let (dir, data) = (tempdir().unwrap(), tempdir().unwrap());
            repo_with_a_new_log_line(dir.path());
            let row = serde_json::json!({
                "ts": (Utc::now() - TimeDelta::hours(2)).to_rfc3339(), "role": "user", "text": format!("金鑰{key}先放這"),
            });
            let log = dir.path().join("memory/conversation-log.jsonl");
            std::fs::write(&log, format!("{row}\n")).unwrap();
            let mut spec = quiet_spec();
            spec.credential_check = asked;
            let (audit, d) = (VecAudit::default(), CountingDispatcher::new());
            let a = agent_at(if asked { "credential-check-on" } else { "credential-check-off" }, dir.path().to_path_buf());

            let res = run_agent_maintenance(&spec, &a, &d, &audit, now_tw(), data.path()).await;

            assert!(std::fs::read_to_string(&log).unwrap().contains(&key), "the log keeps what was said");
            assert_eq!(git(dir.path(), &["status", "--porcelain", "memory/conversation-log.jsonl"]), "", "{res:?}");
            if !asked {
                assert_eq!(res.credential_note, "", "{res:?}");
                assert!(audit.action("credential_check").is_none());
                continue;
            }
            assert!(res.credential_note.starts_with("1 則新訊息看起來有帳密或金鑰（"), "{res:?}");
            assert!(!res.credential_note.contains(&key), "{res:?}");
            assert!(res.problem, "a marked message makes the report worth sending");
            let logged = audit.action("credential_check").expect("audit row");
            assert_eq!(logged["detail"]["marked_by_shape"], 1, "{logged}");
            assert!(build_report(&[res]).contains("\n・疑似帳密：1 則新訊息"));
            // The night's check finished, so the message is not read again;
            // no report has gone out yet, so the finding is still carried.
            let again = run_agent_maintenance(&spec, &a, &d, &audit, now_tw(), data.path()).await;
            assert!(again.credential_note.starts_with("先前報告沒送到的：1 則新訊息"), "{again:?}");
            assert!(again.problem, "{again:?}");
        }
    }

    /// A finding is let go only when the report that carries it was
    /// delivered: refused, the next night's report carries it again;
    /// delivered, the night after is quiet.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_credential_finding_rides_on_the_reports_until_one_is_delivered() {
        let key = ["gh", "p_", &"a1".repeat(18)].concat();
        let (dir, data) = (tempdir().unwrap(), tempdir().unwrap());
        repo_with_a_new_log_line(dir.path());
        let row = serde_json::json!({
            "ts": (Utc::now() - TimeDelta::hours(2)).to_rfc3339(), "role": "user", "text": format!("金鑰{key}先放這"),
        });
        std::fs::write(dir.path().join("memory/conversation-log.jsonl"), format!("{row}\n")).unwrap();
        let agents = [agent_at("credential-report", dir.path().to_path_buf())];
        let spec = MaintenanceSpec { credential_check: true, disk_cleanup: false, disk_warn_free_gib: Some(0), ..quiet_spec() };
        let login = serde_json::json!({
            "loggedIn": true, "subscriptionType": "max", "loginExpiresAt": (Utc::now() + TimeDelta::days(30)).to_rfc3339(),
        })
        .to_string();
        let d = CountingDispatcher::new();
        let night = |accepted: bool| {
            let mut sent = Vec::new();
            let run = run_maintenance_with(
                &spec,
                &agents,
                &d,
                &NullAudit,
                Some("credential-report"),
                data.path(),
                None,
                async { parse_auth_status(&login).unwrap() },
                |report| {
                    sent.push(report);
                    std::future::ready(accepted)
                },
            );
            tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(run));
            sent.concat()
        };
        let refused = night(false);
        assert!(refused.contains("・疑似帳密：1 則新訊息看起來有帳密或金鑰"), "{refused}");
        // A night the agent is in a conversation: its maintenance is skipped,
        // the finding still owed is on the report all the same.
        let busy = {
            let _turn = crate::bot::agent_turn::try_acquire(&agents[0].handle).expect("free");
            night(false)
        };
        assert!(busy.contains("本次維護略過"), "{busy}");
        assert!(busy.contains("・疑似帳密：先前報告沒送到的：1 則新訊息"), "{busy}");
        // A night the log cannot be read: the delivered report says only
        // that, so the finding it did not carry is still owed.
        let log = dir.path().join("memory/conversation-log.jsonl");
        let aside = dir.path().join("memory/conversation-log.aside");
        std::fs::rename(&log, &aside).unwrap();
        std::fs::create_dir(&log).unwrap();
        let unreadable = night(true);
        assert!(unreadable.contains("・疑似帳密：今晚沒檢查：讀不到新訊息"), "{unreadable}");
        std::fs::remove_dir(&log).unwrap();
        std::fs::rename(&aside, &log).unwrap();
        let carried = night(true);
        assert!(carried.contains("・疑似帳密：先前報告沒送到的：1 則新訊息"), "{carried}");
        let quiet = night(true);
        assert!(!quiet.contains("疑似帳密"), "{quiet}");
    }

    /// Call-site guard: the check's place in the log is saved after the
    /// check has run, and both happen before rotation moves the day's rows
    /// out of the live log. Saved first, a restart during the check would
    /// lose the night's messages; run after rotation, it would not see them.
    #[test]
    fn the_credential_check_runs_before_rotation_and_saves_its_place_last() {
        let src = include_str!("maintenance.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let run = &body[body.find("async fn run_agent_maintenance(").expect("run")..];
        let at = |needle: &[&str]| run.find(&needle.concat()).unwrap_or_else(|| panic!("{}", needle.concat()));
        let read = at(&["credential_check::", "Fresh::read(data_dir, &name, &repo, Utc::now())"]);
        let asked = at(&["credential_check::", "run(credential_check::DISPATCHER, &binary, &name, &fresh.spoken).await"]);
        let saved = at(&["fresh", ".done(found.map(|found| found.note))"]);
        let rotated = at(&["match rotate_", "conversation_log("]);
        assert!(read < asked && asked < saved && saved < rotated, "{read} {asked} {saved} {rotated}");
    }

    #[test]
    fn the_credential_check_is_off_unless_the_job_asks_for_it() {
        assert!(!MaintenanceSpec::default().credential_check);
        assert!(!serde_yaml::from_str::<MaintenanceSpec>("{}").unwrap().credential_check);
        assert!(serde_yaml::from_str::<MaintenanceSpec>("credential_check: true").unwrap().credential_check);
    }
}
