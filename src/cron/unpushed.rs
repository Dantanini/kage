//! Memory commits that exist only on this machine.
//!
//! The nightly turn is asked to push, and kage commits its own records. After
//! the turn kage pushes whatever is still only here ([`push`]), then checks
//! whether the commits reached the remote, so the nightly report can say so
//! every night until they do.
//!
//! The check ([`inspect`]) is read-only: it compares with the remote state
//! git already knows about and never fetches or changes a ref. The push is a
//! plain one: never forced, the repository's hooks run, and nothing is sent
//! when an outgoing commit adds something that looks like a key.
//!
//! A turn can ask for its commits to stay here ([`Hold`]). The request is
//! kept with the repository and stays in force on later nights, until a tidy
//! turn that was told about it does not repeat it, or nothing is left to push.

use std::io;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::maintenance::{run_git, secret_content, truncate};
use crate::kokoro::repo_files;

/// How old a commit nobody was asked to push may be before it counts as stuck.
/// Less than a day, so a commit left by one nightly run is overdue at the next
/// one even when that run gets to the repository a little earlier.
const OVERDUE_SECS: i64 = 20 * 3600;

/// The nightly turn starts a line with this to say why it did not push.
pub(super) const REASON_LABEL: &str = "未推送原因";

/// The nightly turn starts a line with this to keep tonight's commits off the
/// remote; kage then does not push either.
pub(super) const HOLD_LABEL: &str = "先不要推";

/// A turn's request to keep this repository's commits off the remote.
///
/// Kept between nights on purpose: a night without a tidy turn has nobody to
/// repeat the request, and pushing then would send exactly the commits the
/// turn asked to keep here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Hold {
    /// When the request was first made.
    pub since: DateTime<Utc>,
    /// Why, in the turn's words, fit to quote.
    pub reason: String,
    /// The branch checked out when it was made or last repeated (`None`:
    /// not on a branch).
    #[serde(default)]
    pub branch: Option<String>,
}

/// The branch checked out in `repo`, if it is on one.
pub(super) async fn current_branch(repo: &Path) -> Option<String> {
    let head = run_git(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"]).await.ok()?;
    Some(head.trim().to_string()).filter(|b| !b.is_empty())
}

/// What stands in for the reason when the stored request cannot be read.
const UNREADABLE_HOLD: &str = "暫緩紀錄讀不出來，當成仍在暫緩";

/// The request in force for `repo`, if any. Kept in the repo among kage's
/// scratch files (never committed, never counted as a change). `None` = none.
///
/// A file that is there but cannot be read or made sense of (cut short by a
/// failed write, say) counts as a request in force, made on no branch in
/// particular: it then lasts until a turn says the commits can go. Reading it
/// as "none" would push what was asked to stay.
pub(super) fn load_hold(repo: &Path) -> Option<Hold> {
    let path = repo_files::PUSH_HOLD.path(repo);
    // Only a plain file is read: never through a link put in its place.
    let meta = path.symlink_metadata().ok().filter(|m| m.is_file())?;
    let stored = std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str::<Hold>(&text).ok());
    let Some(kept) = stored else {
        let since = meta.modified().map(DateTime::<Utc>::from).unwrap_or_else(|_| Utc::now());
        return Some(Hold { since, reason: UNREADABLE_HOLD.to_string(), branch: None });
    };
    // Anything working in the repo can write this file; what is read from it
    // goes into the report and the prompt, so it is made fit to quote again.
    let reason = kept.reason.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(Hold { since: kept.since, reason: fit_to_quote(&reason), branch: kept.branch })
}

/// Record the request in force for `repo`, or that there is none any more.
pub(super) fn store_hold(repo: &Path, hold: Option<&Hold>) -> io::Result<()> {
    let path = repo_files::PUSH_HOLD.path(repo);
    // Never write through a link someone put in its place.
    let in_the_way = path.symlink_metadata().is_ok_and(|m| !m.is_file());
    let Some(hold) = hold else {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    };
    if in_the_way {
        std::fs::remove_file(&path)?;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string(hold).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    std::fs::write(path, json)
}

/// The request in force once tonight's turn is over.
///
/// `asked_tonight`: the reason tonight's turn gave for holding, if it gave
/// one. `released`: tonight's turn said the commits can go. `branch`: the one
/// checked out now, which a request made or repeated tonight is about.
///
/// Only a turn saying so ends the request. Silence does not: a turn that
/// overlooks the question, or whose reply is cut short, must not send out
/// what an earlier turn asked to keep here. Asked for both in one reply, the
/// commits stay.
pub(super) fn hold_after(
    kept: Option<&Hold>,
    asked_tonight: Option<&str>,
    released: bool,
    now: DateTime<Utc>,
    branch: Option<&str>,
) -> Option<Hold> {
    match asked_tonight {
        Some(reason) => Some(Hold {
            since: kept.map_or(now, |k| k.since),
            reason: reason.to_string(),
            branch: branch.map(str::to_string),
        }),
        None if released => None,
        None => kept.cloned(),
    }
}

/// Whether `hold` has nothing left to hold back: its branch is checked out
/// and every commit of it is known to be where kage's push would send it
/// (the same place [`push`] compares with — which need not be the remote the
/// report looks at). Another branch being in step says nothing about the
/// commits the request is about, and neither does a branch with nowhere to
/// push to.
///
/// Asked at the start of a night, before kage commits its own records:
/// those are new commits, not the ones the request was made for.
pub(super) async fn hold_is_spent(repo: &Path, hold: &Hold) -> bool {
    hold.branch == current_branch(repo).await
        && run_git(repo, &["rev-parse", "--verify", "--quiet", PUSH_DEST]).await.is_ok()
        && matches!(distance(repo, PUSH_DEST).await, Ok((_, 0)))
}

/// The part of the nightly prompt that tells the tidy turn a request to hold
/// is in force, and how to keep or end it.
pub(super) fn hold_note(hold: &Hold) -> String {
    format!(
        "\n\n== 暫緩推送中 ==\n\
         {day} 的整理回合要求先不要把這個倉的提交推上遠端，原因：「{reason}」。\
         從那之後 kage 沒有代推，夜間報告每晚都列著。\n\
         今晚請重新判斷：還不該推，就不要推（要更新原因就在回報裡再寫一次「{label}：」加原因；\
         什麼都不寫也會繼續暫緩）。\
         可以推了，就在回報裡另起一行寫「{release}：」加一句話原因——kage 看到這一行才會解除暫緩，\
         並在你結束之後把這些提交推上遠端。",
        day = day_label(hold.since),
        reason = hold.reason,
        label = HOLD_LABEL,
        release = RELEASE_LABEL,
    )
}

/// `MM/DD`, in the timezone the reports are written in.
fn day_label(at: DateTime<Utc>) -> String {
    at.with_timezone(&super::taipei_offset()).format("%m/%d").to_string()
}

/// The nightly turn starts a line with this to end a request to hold that
/// is in force; kage then pushes again.
pub(super) const RELEASE_LABEL: &str = "可以推了";

/// Longest reason quoted in the report, in characters.
const REASON_MAX_CHARS: usize = 120;

/// Where a plain `git push` sends the current branch, as git spells it.
const PUSH_DEST: &str = "@{push}";

/// Longest kage waits for its push before giving up on it for the night.
const PUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Most files named when a push is withheld.
const WITHHELD_FILES_SHOWN: usize = 3;

/// Where the current branch would be pushed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Route {
    /// The branch tracks a remote branch.
    Tracking,
    /// The branch has no usable upstream.
    NoUpstream,
    /// HEAD is not on a branch.
    Detached,
}

/// Commits that are not on the remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Unpushed {
    /// How many commits exist only here.
    pub ahead: usize,
    /// Commit time of the oldest one (Unix seconds).
    pub oldest: i64,
    /// How many commits the remote branch has that this branch does not.
    pub behind: usize,
    pub route: Route,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PushState {
    /// Nothing to compare: no commit yet, or no remote configured.
    NotApplicable,
    /// Every commit is on the remote.
    InSync,
    Ahead(Unpushed),
    /// Git could not answer, in its own words.
    Unknown(String),
}

/// The branch the current one tracks, as git spells it.
pub(super) const UPSTREAM: &str = "@{u}";

/// `(behind, ahead)` between the current branch and `there`.
pub(super) async fn distance(repo: &Path, there: &str) -> Result<(usize, usize), String> {
    let range = format!("{there}...HEAD");
    let out = run_git(repo, &["rev-list", "--left-right", "--count", &range]).await?;
    let mut counts = out.split_whitespace().map(str::parse::<usize>);
    match (counts.next(), counts.next()) {
        (Some(Ok(behind)), Some(Ok(ahead))) => Ok((behind, ahead)),
        _ => Err(format!("git rev-list 輸出看不懂：{}", out.trim())),
    }
}

/// Whether the branch tracks a remote branch that exists locally.
pub(super) async fn has_upstream(repo: &Path) -> bool {
    run_git(repo, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", UPSTREAM])
        .await
        .is_ok()
}

/// Whether the nightly prompt's instruction to push applies: it names `origin`.
pub(super) async fn has_origin(repo: &Path) -> bool {
    run_git(repo, &["remote", "get-url", "origin"]).await.is_ok()
}

pub(super) async fn inspect(repo: &Path) -> PushState {
    read(repo).await.unwrap_or_else(PushState::Unknown)
}

async fn read(repo: &Path) -> Result<PushState, String> {
    let listed = run_git(repo, &["remote"]).await?;
    let remotes: Vec<&str> = listed.lines().collect();
    if remotes.is_empty() {
        return Ok(PushState::NotApplicable);
    }
    if let Err(e) = run_git(repo, &["rev-parse", "--verify", "--quiet", "HEAD"]).await {
        // A branch without a commit fails silently; anything else says why.
        return if e.trim().is_empty() { Ok(PushState::NotApplicable) } else { Err(e) };
    }
    let head = run_git(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"]).await.ok();
    let branch = head.as_deref().map(str::trim);
    let tracked = match branch {
        Some(b) if has_upstream(repo).await => {
            run_git(repo, &["config", "--get", &format!("branch.{b}.remote")]).await.ok()
        }
        _ => None,
    };
    let tracked = tracked.as_deref().map(str::trim);
    let route = match (branch, tracked) {
        (None, _) => Route::Detached,
        (_, None) => Route::NoUpstream,
        _ => Route::Tracking,
    };
    // Compare with where a push goes, which need not be where the branch
    // pulls from: `origin`, as the nightly prompt says, when there is one.
    let remote = remotes.iter().copied().find(|r| *r == "origin").or(tracked).unwrap_or(remotes[0]);
    //
    // A push goes to the remote's branch of the same name when there is one,
    // and to the tracked branch only when there is none: a branch may track
    // the remote's main branch and be pushed under its own name. Compared
    // with what it tracks, its pushed commits would be listed every night.
    let same_name = format!("refs/remotes/{remote}/{}", branch.unwrap_or_default());
    let pushed_by_name =
        branch.is_some() && run_git(repo, &["rev-parse", "--verify", "--quiet", &same_name]).await.is_ok();
    let pulls_from_there = tracked == Some(remote);
    let there = if pushed_by_name { Some(same_name) } else { pulls_from_there.then(|| UPSTREAM.to_string()) };
    let (behind, mut range) = match &there {
        Some(there) => (distance(repo, there).await?.0, vec![format!("{there}..HEAD")]),
        // The remote has no branch to compare with, so a commit counts as
        // pushed when any of its branches has it.
        None => (0, vec!["HEAD".to_string(), "--not".to_string(), format!("--remotes={remote}")]),
    };
    // What the tracked branch already has is on the remote as well: commits
    // pulled from it are not this machine's alone, whatever name the push
    // goes under.
    if pushed_by_name && pulls_from_there {
        range.push(format!("^{UPSTREAM}"));
    }
    // `<commit time> <hash>` per line.
    let mut args = vec!["rev-list", "--timestamp"];
    args.extend(range.iter().map(String::as_str));
    let listed = run_git(repo, &args).await?;
    let times = listed
        .lines()
        .map(|l| l.split(' ').next().unwrap_or_default().parse::<i64>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("git rev-list 輸出看不懂：{e}"))?;
    Ok(match times.iter().min() {
        None => PushState::InSync,
        Some(&oldest) => PushState::Ahead(Unpushed { ahead: times.len(), oldest, behind, route }),
    })
}

/// What kage's own push came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Pushed {
    /// Nothing was sent: nothing to push, nowhere a plain push would go, or
    /// the remote has commits this branch lacks (it would be refused).
    NotTried,
    /// This many commits reached the remote.
    Done(usize),
    /// Held back: an outgoing commit adds something that looks like a key to
    /// these files.
    Withheld(Vec<String>),
    /// Git refused or did not finish in time; why, fit to quote.
    Failed(String),
}

/// Whether `repo` is the top folder of a work tree (and not a folder
/// somewhere inside one).
async fn is_top_level(repo: &Path) -> bool {
    run_git(repo, &["rev-parse", "--show-prefix"]).await.is_ok_and(|prefix| prefix.trim().is_empty())
}

/// Where a plain push of the current branch goes: the remote's name and the
/// branch there. `None` when HEAD is not on a branch, git names no single
/// destination for it, or the remote's branches are not kept under the usual
/// `refs/remotes/<remote>/` (the branch there cannot be named with certainty).
async fn push_target(repo: &Path) -> Option<(String, String)> {
    let head = run_git(repo, &["symbolic-ref", "--quiet", "HEAD"]).await.ok()?;
    // The remote, and the local copy of the branch a push updates there.
    let named = run_git(repo, &["for-each-ref", "--format=%(push:remotename)%09%(push)", head.trim()]).await.ok()?;
    let (remote, copy) = named.trim_end_matches(['\r', '\n']).split_once('\t')?;
    let branch = copy.strip_prefix("refs/remotes/")?.strip_prefix(remote)?.strip_prefix('/')?;
    (!remote.is_empty() && !branch.is_empty()).then(|| (remote.to_string(), format!("refs/heads/{branch}")))
}

/// Push the current branch's commits that are not on the remote yet.
///
/// An ordinary push of this one branch to where a plain `git push` sends it:
/// never forced, the repository's own hooks run, and no credentials are asked
/// for. Tried once; the caller reports what is left.
pub(super) async fn push(repo: &Path) -> Pushed {
    // A folder inside some other repository's work tree is not a repository
    // of its own: that repository's commits are not this folder's to send.
    if !is_top_level(repo).await {
        return Pushed::NotTried;
    }
    if run_git(repo, &["rev-parse", "--verify", "--quiet", PUSH_DEST]).await.is_err() {
        return Pushed::NotTried;
    }
    let Some((remote, there)) = push_target(repo).await else {
        return Pushed::NotTried;
    };
    let ahead = match distance(repo, PUSH_DEST).await {
        Ok((0, ahead)) if ahead > 0 => ahead,
        // Nothing to send, or a push that would be refused, or git could not
        // say — the check afterwards reports whichever it is.
        _ => return Pushed::NotTried,
    };
    match outgoing_key_files(repo).await {
        Ok(files) if files.is_empty() => {}
        Ok(files) => return Pushed::Withheld(files),
        Err(e) => return Pushed::Failed(format!("讀不到要推出去的內容：{}", quotable(&e))),
    }
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C")
        .arg(repo)
        // Named in full: only the commits that were read above go out. A bare
        // `git push` sends every matching branch when the repository is set
        // up that way, and those were not looked at.
        // Nothing rides along either: no tags that point into the branch, no
        // commits of a repository nested in this one — whatever the
        // repository's settings say.
        .args(["push", "--quiet", "--no-follow-tags", "--recurse-submodules=no"])
        .args(["--", &remote, &format!("HEAD:{there}")])
        // Nobody is there to type a password in the middle of the night.
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(PUSH_TIMEOUT, cmd.output()).await {
        Err(_) => Pushed::Failed(format!("{} 秒內沒有完成", PUSH_TIMEOUT.as_secs())),
        Ok(Err(e)) => Pushed::Failed(format!("git 起不來：{e}")),
        Ok(Ok(out)) if out.status.success() => Pushed::Done(ahead),
        Ok(Ok(out)) => {
            let err = String::from_utf8_lossy(&out.stderr);
            let err = if err.trim().is_empty() { String::from_utf8_lossy(&out.stdout) } else { err };
            Pushed::Failed(quotable(&err))
        }
    }
}

/// Longest piece of one line of the listing read at a time. A longer line
/// (a file without line ends) is read in pieces of this size.
const PATCH_PIECE_MAX: u64 = 1024 * 1024;

/// How much of the end of one piece of a long line is read again in front of
/// the next piece, so a key lying across the cut is still seen whole. Far
/// longer than any key recognised.
const PATCH_PIECE_OVERLAP: usize = 8 * 1024;

/// Files in which a commit about to be pushed adds a line that looks like a
/// key, each named once, in the order met.
///
/// The listing is read as git writes it, piece by piece, so what it takes in
/// memory does not grow with what is being pushed.
async fn outgoing_key_files(repo: &Path) -> Result<Vec<String>, String> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    let range = format!("{PUSH_DEST}..HEAD");
    let mut child = tokio::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        // `--cc`: a merge is listed too, with what its result has that none
        // of its parents had (a key typed in while resolving a conflict).
        // `--text`: a file git takes for binary is listed line by line like
        // any other, instead of only being named as different.
        .args(["-c", "core.quotePath=false", "log", "-p", "--cc", "--text"])
        .args(["--no-color", "--no-ext-diff", "--no-textconv", "--format=", &range])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("git spawn 失敗: {e}"))?;
    let mut listing = tokio::io::BufReader::new(child.stdout.take().ok_or("git 沒有輸出")?);
    let mut keys = PatchKeys::default();
    let mut piece = Vec::new();
    loop {
        piece.clear();
        let read = (&mut listing).take(PATCH_PIECE_MAX).read_until(b'\n', &mut piece).await;
        match read {
            Ok(0) => break,
            Ok(_) => keys.piece(&piece),
            Err(e) => return Err(format!("讀 git 輸出失敗: {e}")),
        }
    }
    let done = child.wait_with_output().await.map_err(|e| format!("git 沒有結束: {e}"))?;
    if !done.status.success() {
        return Err(String::from_utf8_lossy(&done.stderr).to_string());
    }
    Ok(keys.files)
}

/// The files of a `git log -p --cc` listing whose added lines hold something
/// that looks like a key. In a merge's listing a line counts as added when
/// none of the parents had it.
#[cfg(test)]
fn key_files_in_patch(patch: &str) -> Vec<String> {
    let mut keys = PatchKeys::default();
    for line in patch.split_inclusive('\n') {
        keys.piece(line.as_bytes());
    }
    keys.files
}

/// Reads a `git log -p --cc` listing a piece at a time: a whole line with
/// its line end, or part of a line too long to take in at once.
#[derive(Default)]
struct PatchKeys {
    /// Files with an added line that looks like a key, in the order met.
    files: Vec<String>,
    /// The file the lines being read belong to.
    file: Option<String>,
    /// Inside a hunk: how many parents each line is marked against (one
    /// column of marks per parent). 0 = not in a hunk.
    columns: usize,
    /// The line being read did not end with the last piece; whether it is an
    /// added line.
    unfinished: Option<bool>,
    /// The end of what has been read of an unfinished added line.
    tail: Vec<u8>,
}

impl PatchKeys {
    fn piece(&mut self, piece: &[u8]) {
        let ends_line = piece.ends_with(b"\n");
        let line = piece.strip_suffix(b"\n").unwrap_or(piece);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        // The rest of a line already begun: its marks were in the first piece.
        if let Some(added) = self.unfinished.take() {
            if added {
                // Read with the end of the piece before it in front.
                let mut seen = std::mem::take(&mut self.tail);
                seen.extend_from_slice(line);
                if secret_content(&seen) {
                    self.name_file();
                }
                if !ends_line {
                    self.tail = seen[seen.len().saturating_sub(PATCH_PIECE_OVERLAP)..].to_vec();
                }
            }
            self.unfinished = (!ends_line).then_some(added);
            return;
        }
        let mut added = false;
        if [&b"diff --git "[..], b"diff --cc ", b"diff --combined "].iter().any(|start| line.starts_with(start)) {
            (self.file, self.columns) = (None, 0);
        } else if self.columns == 0 && line.starts_with(b"+++ ") {
            let name = String::from_utf8_lossy(&line[b"+++ ".len()..]);
            let name = name.trim_end_matches('\t');
            self.file = Some(name.strip_prefix("b/").unwrap_or(name).to_string());
        } else if let Some(parents) = hunk_parents(line) {
            self.columns = parents;
        } else if self.columns > 0 && line.len() >= self.columns && line[..self.columns].iter().all(|mark| *mark == b'+') {
            added = true;
            let content = &line[self.columns..];
            if secret_content(content) {
                self.name_file();
            }
            if !ends_line {
                self.tail = content[content.len().saturating_sub(PATCH_PIECE_OVERLAP)..].to_vec();
            }
        }
        self.unfinished = (!ends_line).then_some(added);
    }

    fn name_file(&mut self) {
        let name = self.file.as_deref().unwrap_or("（檔名讀不到）");
        if !self.files.iter().any(|f| f == name) {
            self.files.push(name.to_string());
        }
    }
}

/// For a hunk header (`@@ … @@`, or `@@@ … @@@` in a merge's listing): how
/// many parents its lines are marked against.
fn hunk_parents(line: &[u8]) -> Option<usize> {
    let marks = line.iter().take_while(|b| **b == b'@').count();
    (marks >= 2 && line.get(marks) == Some(&b' ')).then(|| marks - 1)
}

/// Git's own words, fit to quote in the report: no login from a remote's
/// address, nothing that looks like a key, and cut short.
fn quotable(err: &str) -> String {
    static LOGIN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let login = LOGIN.get_or_init(|| regex::Regex::new(r"://[^/\s@]+@").expect("static pattern"));
    let err = login.replace_all(err.trim(), "://");
    if secret_content(err.as_bytes()) {
        return "git 的訊息裡有像金鑰的內容，沒有轉貼".to_string();
    }
    let one_line = err.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate(&without_codes(&one_line), REASON_MAX_CHARS)
}

/// Who was responsible for pushing tonight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Turn<'a> {
    /// No nightly turn finished with the instruction to push.
    NotAsked,
    /// A turn finished with that instruction; the reason it gave for not
    /// pushing, if any.
    Asked(Option<&'a str>),
    /// A turn asked for the commits to stay off the remote — tonight, or on
    /// an earlier night with the request still in force.
    Held(&'a Hold),
}

/// One line for the nightly report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Finding {
    pub note: String,
    /// False for commits so fresh that nobody has had a chance to push them.
    pub problem: bool,
}

/// What the report should say about `state`, or `None` when there is nothing
/// to say. Depends only on the repository as it is now, so the same commits
/// are listed every night until they are on the remote.
pub(super) fn finding(state: &PushState, turn: Turn<'_>, pushed: &Pushed, now: i64) -> Option<Finding> {
    let u = match state {
        // kage's push goes where git sends the branch, which need not be the
        // remote compared with here: a push that did not go through is said
        // all the same.
        PushState::NotApplicable | PushState::InSync => {
            return attempt_note(pushed).map(|note| Finding { note, problem: true });
        }
        PushState::Unknown(e) => {
            return Some(Finding {
                note: format!("讀不到有沒有推上遠端：{}", truncate(e, 200)),
                problem: true,
            });
        }
        PushState::Ahead(u) => u,
    };
    let age = now.saturating_sub(u.oldest).max(0);
    let mut why = Vec::new();
    match u.route {
        Route::Tracking => {}
        Route::NoUpstream => why.push("目前分支沒有設定上游分支".to_string()),
        Route::Detached => why.push("目前不在任何分支上".to_string()),
    }
    if u.behind > 0 {
        why.push(format!("遠端另有 {} 筆本機沒有的提交，直接推會被拒絕", u.behind));
    }
    // kage's own attempt first: it is the last thing that happened.
    let attempt = attempt_note(pushed);
    let tried = attempt.is_some();
    why.extend(attempt);
    match turn {
        Turn::Held(hold) => {
            why.push(format!("整理回合說先不要推（{} 起）：「{}」", day_label(hold.since), hold.reason));
        }
        Turn::Asked(Some(reason)) => why.push(format!("整理回合說「{reason}」")),
        Turn::Asked(None) if !tried => why.push("整理回合結束後仍沒推上去，也沒說明原因".to_string()),
        Turn::NotAsked if !tried => why.push("今晚沒有整理回合負責推送".to_string()),
        Turn::Asked(None) | Turn::NotAsked => {}
    }
    Some(Finding {
        note: format!(
            "{} 筆提交只在本機、沒推上遠端，最舊的一筆是 {}前；原因：{}",
            u.ahead,
            age_label(age),
            why.join("；")
        ),
        problem: u.behind > 0
            || age >= OVERDUE_SECS
            || tried
            || matches!(turn, Turn::Asked(_) | Turn::Held(_)),
    })
}

/// What a push by kage that did not go through came to, for the report.
/// `None` when it was not tried or went through.
fn attempt_note(pushed: &Pushed) -> Option<String> {
    match pushed {
        Pushed::Failed(e) => Some(format!("kage 推送失敗：{e}")),
        Pushed::Withheld(files) => {
            let shown: Vec<&str> = files.iter().take(WITHHELD_FILES_SHOWN).map(String::as_str).collect();
            let more = match files.len().saturating_sub(shown.len()) {
                0 => String::new(),
                n => format!(" 等 {} 個檔", n + shown.len()),
            };
            Some(format!("要推出去的提交裡有像金鑰的內容（{}{more}），kage 沒有推", shown.join("、")))
        }
        Pushed::NotTried | Pushed::Done(_) => None,
    }
}

fn age_label(secs: i64) -> String {
    match secs / 3600 {
        0 => "不到 1 小時".to_string(),
        h if h < 24 => format!("{h} 小時"),
        h => format!("{} 天", h / 24),
    }
}

/// The reason the nightly turn gave for not pushing: the last line of its
/// reply that starts with [`REASON_LABEL`], list and bold marks aside.
pub(super) fn reason_from_reply(reply: &str) -> Option<String> {
    labelled_line(reply, REASON_LABEL)
}

/// Why the nightly turn wants tonight's commits kept off the remote: the last
/// line of its reply that starts with [`HOLD_LABEL`], read like the reason.
pub(super) fn hold_from_reply(reply: &str) -> Option<String> {
    labelled_line(reply, HOLD_LABEL)
}

/// Why the nightly turn says the held commits can go: the last line of its
/// reply that starts with [`RELEASE_LABEL`], read like the reason.
pub(super) fn release_from_reply(reply: &str) -> Option<String> {
    labelled_line(reply, RELEASE_LABEL)
}

/// What follows `label` on the last line of `reply` that starts with it,
/// fit to quote.
fn labelled_line(reply: &str, label: &str) -> Option<String> {
    let marks = |c: char| c.is_whitespace() || "*_`-・•>#".contains(c);
    let reason = reply.lines().rev().find_map(|line| {
        let rest = line.trim_start_matches(marks).strip_prefix(label)?;
        let rest = rest.trim_start_matches(marks).strip_prefix(['：', ':'])?;
        Some(rest.trim_matches(marks)).filter(|r| !r.is_empty())
    })?;
    Some(fit_to_quote(reason))
}

/// A turn's one-line reason, fit to quote: nothing that looks like a key, no
/// long codes, and cut short.
fn fit_to_quote(reason: &str) -> String {
    if secret_content(reason.as_bytes()) {
        return "說明裡有像金鑰的內容，沒有轉貼".to_string();
    }
    truncate(&without_codes(reason), REASON_MAX_CHARS)
}

/// `text` with every long run of mixed letters and digits left out. Keys and
/// tokens look like that whoever issues them, also with Markdown's backslashes
/// in between; the reason reads the same without them.
fn without_codes(text: &str) -> String {
    static RUN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let run = RUN.get_or_init(|| regex::Regex::new(r"[0-9A-Za-z_+=\\-]{20,}").expect("static pattern"));
    run.replace_all(text, |found: &regex::Captures| {
        let has = |test: fn(&u8) -> bool| found[0].as_bytes().iter().any(test);
        if has(u8::is_ascii_digit) && has(u8::is_ascii_alphabetic) {
            "（長字串略）".to_string()
        } else {
            found[0].to_string()
        }
    })
    .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::{tempdir, TempDir};

    const HOUR: i64 = 3600;
    const DAY: i64 = 24 * HOUR;
    const NOW: i64 = 1_900_000_000;

    fn git_at(dir: &Path, when: i64, args: &[&str]) -> String {
        let date = format!("{when} +0000");
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=Test Runner", "-c", "user.email=runner@example.invalid"])
            .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
            .args(args)
            .env("GIT_COMMITTER_DATE", &date)
            .env("GIT_AUTHOR_DATE", &date)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        git_at(dir, NOW, args)
    }

    fn commit(dir: &Path, name: &str, when: i64) {
        std::fs::write(dir.join(name), name).unwrap();
        git(dir, &["add", "--", name]);
        git_at(dir, when, &["commit", "--quiet", "-m", name]);
    }

    /// `<tmp>/repo` with one pushed commit, and its bare remote.
    fn pushed_repo() -> (TempDir, std::path::PathBuf) {
        let tmp = tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(tmp.path(), &["init", "--quiet", "--bare", "-b", "main", "remote.git"]);
        git(&repo, &["init", "--quiet", "-b", "main"]);
        git(&repo, &["remote", "add", "origin", "../remote.git"]);
        commit(&repo, "first", NOW - 30 * DAY);
        git(&repo, &["push", "--quiet", "-u", "origin", "main"]);
        (tmp, repo)
    }

    /// A commit from another machine, fetched but not merged.
    fn remote_gains_a_commit(tmp: &TempDir, repo: &Path) {
        let other = tmp.path().join("other");
        git(tmp.path(), &["clone", "--quiet", "remote.git", "other"]);
        commit(&other, "elsewhere", NOW - DAY);
        git(&other, &["push", "--quiet"]);
        git(repo, &["fetch", "--quiet"]);
    }

    #[tokio::test]
    async fn pushed_commits_need_no_line() {
        let (_tmp, repo) = pushed_repo();
        assert_eq!(inspect(&repo).await, PushState::InSync);
        assert_eq!(finding(&PushState::InSync, Turn::Asked(None), &Pushed::NotTried, NOW), None);
    }

    #[tokio::test]
    async fn the_count_and_the_oldest_unpushed_commit_are_reported() {
        let (_tmp, repo) = pushed_repo();
        commit(&repo, "older", NOW - 9 * DAY);
        commit(&repo, "newer", NOW - HOUR);

        let state = inspect(&repo).await;
        assert_eq!(
            state,
            PushState::Ahead(Unpushed {
                ahead: 2,
                oldest: NOW - 9 * DAY,
                behind: 0,
                route: Route::Tracking
            })
        );
        let found = finding(&state, Turn::NotAsked, &Pushed::NotTried, NOW).unwrap();
        assert!(found.problem, "{found:?}");
        assert!(found.note.contains("2 筆") && found.note.contains("9 天"), "{found:?}");
        assert!(!found.note.contains("遠端另有"), "the remote has nothing new: {found:?}");
        // Nothing was pushed in between, so the next night says it again.
        let next = finding(&inspect(&repo).await, Turn::NotAsked, &Pushed::NotTried, NOW + DAY).unwrap();
        assert!(next.problem && next.note.contains("10 天"), "{next:?}");
    }

    #[tokio::test]
    async fn a_fresh_commit_is_listed_but_is_a_problem_only_if_a_turn_should_have_pushed_it() {
        let (_tmp, repo) = pushed_repo();
        commit(&repo, "tonight", NOW - 60);
        let state = inspect(&repo).await;

        let quiet = finding(&state, Turn::NotAsked, &Pushed::NotTried, NOW).unwrap();
        assert!(!quiet.problem, "nobody has had a chance to push it: {quiet:?}");
        assert!(quiet.note.contains("1 筆") && quiet.note.contains("不到 1 小時"), "{quiet:?}");

        let asked = finding(&state, Turn::Asked(None), &Pushed::NotTried, NOW).unwrap();
        assert!(asked.problem && asked.note.contains("沒說明原因"), "{asked:?}");
        let told = finding(&state, Turn::Asked(Some("the remote refused it")), &Pushed::NotTried, NOW).unwrap();
        assert!(told.problem && told.note.contains("the remote refused it"), "{told:?}");
    }

    #[tokio::test]
    async fn last_nights_commit_is_overdue_even_when_this_run_starts_earlier() {
        let (_tmp, repo) = pushed_repo();
        commit(&repo, "last-night", NOW - 23 * HOUR);
        let found = finding(&inspect(&repo).await, Turn::NotAsked, &Pushed::NotTried, NOW).unwrap();
        assert!(found.problem && found.note.contains("23 小時"), "{found:?}");
        // The same commit earlier that day was still waiting for its first night.
        let earlier = finding(&inspect(&repo).await, Turn::NotAsked, &Pushed::NotTried, NOW - 4 * HOUR).unwrap();
        assert!(!earlier.problem && earlier.note.contains("19 小時"), "{earlier:?}");
    }

    #[test]
    fn ages_are_given_in_hours_for_a_day_and_then_in_days() {
        assert_eq!(age_label(HOUR - 1), "不到 1 小時");
        assert_eq!(age_label(DAY - 1), "23 小時");
        assert_eq!(age_label(DAY), "1 天");
    }

    #[tokio::test]
    async fn a_diverged_branch_says_a_plain_push_is_refused() {
        let (tmp, repo) = pushed_repo();
        commit(&repo, "tonight", NOW - 60);
        remote_gains_a_commit(&tmp, &repo);

        assert_eq!(distance(&repo, UPSTREAM).await, Ok((1, 1)));
        let found = finding(&inspect(&repo).await, Turn::NotAsked, &Pushed::NotTried, NOW).unwrap();
        assert!(found.problem, "waiting does not resolve this: {found:?}");
        assert!(found.note.contains("遠端另有 1 筆") && found.note.contains("會被拒絕"), "{found:?}");
    }

    #[tokio::test]
    async fn only_being_behind_is_not_unpushed() {
        let (tmp, repo) = pushed_repo();
        remote_gains_a_commit(&tmp, &repo);
        assert_eq!(inspect(&repo).await, PushState::InSync);
    }

    #[tokio::test]
    async fn a_branch_without_an_upstream_is_compared_with_every_remote_branch() {
        let (_tmp, repo) = pushed_repo();
        git(&repo, &["switch", "--quiet", "-c", "side"]);
        assert_eq!(inspect(&repo).await, PushState::InSync, "the remote already has this commit");

        commit(&repo, "side-work", NOW - 2 * DAY);
        let state = inspect(&repo).await;
        assert!(matches!(&state, PushState::Ahead(u) if u.ahead == 1 && u.route == Route::NoUpstream), "{state:?}");
        let found = finding(&state, Turn::NotAsked, &Pushed::NotTried, NOW).unwrap();
        assert!(found.problem && found.note.contains("沒有設定上游分支"), "{found:?}");
        assert!(!found.note.contains("遠端另有"), "the remote has no such branch: {found:?}");

        git(&repo, &["switch", "--quiet", "--detach"]);
        let found = finding(&inspect(&repo).await, Turn::NotAsked, &Pushed::NotTried, NOW).unwrap();
        assert!(found.problem && found.note.contains("不在任何分支上"), "{found:?}");
    }

    /// Pushed by naming the branch, so it has no upstream, and the remote
    /// branch of that name has moved on since.
    #[tokio::test]
    async fn divergence_is_seen_without_an_upstream_too() {
        let (tmp, repo) = pushed_repo();
        git(&repo, &["branch", "--unset-upstream"]);
        commit(&repo, "tonight", NOW - 60);
        let fresh = finding(&inspect(&repo).await, Turn::NotAsked, &Pushed::NotTried, NOW).unwrap();
        assert!(!fresh.problem, "{fresh:?}");

        remote_gains_a_commit(&tmp, &repo);
        let state = inspect(&repo).await;
        assert!(
            matches!(&state, PushState::Ahead(u) if u.ahead == 1 && u.behind == 1 && u.route == Route::NoUpstream),
            "{state:?}"
        );
        let found = finding(&state, Turn::NotAsked, &Pushed::NotTried, NOW).unwrap();
        assert!(found.problem && found.note.contains("遠端另有 1 筆"), "{found:?}");
    }

    /// The branch pulls from one remote and is pushed to another.
    #[tokio::test]
    async fn a_branch_is_judged_by_the_remote_it_is_pushed_to() {
        let (tmp, repo) = pushed_repo();
        git(tmp.path(), &["init", "--quiet", "--bare", "-b", "main", "central.git"]);
        git(&repo, &["remote", "add", "central", "../central.git"]);
        git(&repo, &["push", "--quiet", "-u", "central", "main"]);

        commit(&repo, "on-origin", NOW - 60);
        git(&repo, &["push", "--quiet", "origin", "main"]);
        assert_eq!(inspect(&repo).await, PushState::InSync, "it is where pushes go");

        commit(&repo, "on-central", NOW - 60);
        git(&repo, &["push", "--quiet", "central", "main"]);
        let state = inspect(&repo).await;
        assert!(matches!(&state, PushState::Ahead(u) if u.ahead == 1 && u.behind == 0), "{state:?}");
    }

    /// The branch pulls from the remote's main branch and is pushed to a
    /// branch of its own name.
    #[tokio::test]
    async fn a_branch_pushed_under_its_own_name_is_judged_by_that_branch() {
        let (tmp, repo) = pushed_repo();
        git(&repo, &["switch", "--quiet", "-c", "topic", "--track", "origin/main"]);
        commit(&repo, "topic-work", NOW - 9 * DAY);
        // Not pushed anywhere yet: the branch it tracks is all there is.
        let state = inspect(&repo).await;
        assert!(matches!(&state, PushState::Ahead(u) if u.ahead == 1 && u.route == Route::Tracking), "{state:?}");

        git(&repo, &["push", "--quiet", "origin", "HEAD"]);
        assert_eq!(git(&repo, &["rev-parse", "--abbrev-ref", UPSTREAM]), "origin/main", "it still pulls from main");
        assert_eq!(inspect(&repo).await, PushState::InSync, "the commit is on the remote");

        // What the main branch gains does not stand in the way of a push.
        remote_gains_a_commit(&tmp, &repo);
        assert_eq!(inspect(&repo).await, PushState::InSync);
        commit(&repo, "more-work", NOW - 60);
        let state = inspect(&repo).await;
        assert_eq!(
            state,
            PushState::Ahead(Unpushed { ahead: 1, oldest: NOW - 60, behind: 0, route: Route::Tracking })
        );

        // The branch of its own name moving on does.
        let other = tmp.path().join("other");
        git(&other, &["switch", "--quiet", "topic"]);
        commit(&other, "topic-elsewhere", NOW - HOUR);
        git(&other, &["push", "--quiet", "origin", "topic"]);
        git(&repo, &["fetch", "--quiet"]);
        let state = inspect(&repo).await;
        assert!(matches!(&state, PushState::Ahead(u) if u.ahead == 1 && u.behind == 1), "{state:?}");
    }

    /// Commits pulled from the tracked branch are on the remote, also when
    /// the branch is pushed under its own name and that branch lacks them.
    #[tokio::test]
    async fn what_was_pulled_from_the_tracked_branch_is_not_unpushed() {
        let (tmp, repo) = pushed_repo();
        git(&repo, &["switch", "--quiet", "-c", "topic", "--track", "origin/main"]);
        commit(&repo, "topic-work", NOW - 9 * DAY);
        git(&repo, &["push", "--quiet", "origin", "HEAD"]);
        remote_gains_a_commit(&tmp, &repo);
        git(&repo, &["merge", "--quiet", "--no-edit", "origin/main"]);

        let state = inspect(&repo).await;
        assert_eq!(
            state,
            PushState::Ahead(Unpushed { ahead: 1, oldest: NOW, behind: 0, route: Route::Tracking }),
            "only the merge is new"
        );

        // Pushed to the tracked branch this time: nothing is left here,
        // though the branch of the same name has not moved.
        git(&repo, &["push", "--quiet", "origin", "HEAD:main"]);
        assert_eq!(inspect(&repo).await, PushState::InSync);
    }

    #[tokio::test]
    async fn a_repository_without_a_remote_or_without_commits_has_nothing_to_compare() {
        let tmp = tempdir().unwrap();
        git(tmp.path(), &["init", "--quiet", "-b", "main"]);
        git(tmp.path(), &["remote", "add", "origin", "../nowhere.git"]);
        assert_eq!(inspect(tmp.path()).await, PushState::NotApplicable, "no commit yet");

        git(tmp.path(), &["remote", "remove", "origin"]);
        commit(tmp.path(), "local", NOW - 9 * DAY);
        assert_eq!(inspect(tmp.path()).await, PushState::NotApplicable, "kept local on purpose");
        assert_eq!(finding(&PushState::NotApplicable, Turn::Asked(None), &Pushed::NotTried, NOW), None);
    }

    #[tokio::test]
    async fn a_folder_git_cannot_read_is_a_problem_not_silence() {
        let tmp = tempdir().unwrap();
        let state = inspect(tmp.path()).await;
        assert!(matches!(state, PushState::Unknown(_)), "{state:?}");
        let found = finding(&state, Turn::NotAsked, &Pushed::NotTried, NOW).unwrap();
        assert!(found.problem && found.note.contains("讀不到"), "{found:?}");
    }

    #[tokio::test]
    async fn looking_changes_no_ref_and_does_not_contact_the_remote() {
        let (tmp, repo) = pushed_repo();
        commit(&repo, "tonight", NOW - 60);
        // The remote moves on without this repository fetching.
        let other = tmp.path().join("other");
        git(tmp.path(), &["clone", "--quiet", "remote.git", "other"]);
        commit(&other, "elsewhere", NOW - DAY);
        git(&other, &["push", "--quiet"]);
        let refs = |dir: &Path| git(dir, &["for-each-ref"]);
        let before = (refs(&repo), refs(&tmp.path().join("remote.git")));

        let state = inspect(&repo).await;

        assert!(matches!(&state, PushState::Ahead(u) if u.behind == 0), "{state:?}");
        assert_eq!((refs(&repo), refs(&tmp.path().join("remote.git"))), before);
        assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    }

    #[test]
    fn the_reason_is_the_last_labelled_line() {
        let reply = "整理了三個檔。\n未推送原因：舊的\n\n- **未推送原因：** the remote refused it\n";
        assert_eq!(reason_from_reply(reply).as_deref(), Some("the remote refused it"));
        assert_eq!(reason_from_reply("未推送原因: hook failed").as_deref(), Some("hook failed"));
        assert_eq!(reason_from_reply("都推上去了"), None);
        assert_eq!(reason_from_reply("沒有未推送原因：這行不算"), None);
        assert_eq!(reason_from_reply("未推送原因："), None);
    }

    #[test]
    fn a_reason_is_kept_short_and_never_repeats_a_token() {
        let long = reason_from_reply(&format!("未推送原因：{}", "長".repeat(500))).unwrap();
        assert!(long.chars().count() <= REASON_MAX_CHARS + 1, "{}", long.chars().count());
        assert!(long.ends_with('…'), "a cut reason says so: {long}");
        let token = ["gh", "p_", &"a".repeat(36)].concat();
        for line in [
            format!("{token} was rejected"),
            format!("遠端拒絕了金鑰{token}已過期"),
            format!("憑證 _{token}_ 已失效"),
        ] {
            let said = reason_from_reply(&format!("未推送原因：{line}")).unwrap();
            assert!(!said.contains(&token), "{said}");
        }
    }

    #[test]
    fn a_long_code_is_left_out_of_the_reason_whatever_its_shape() {
        let body = "a1B2c3D4e5".repeat(4);
        let unknown = ["gl", "pat-", &body].concat();
        let escaped = ["gh", "p\\_", &body].concat();
        for code in [&unknown, &escaped, &body] {
            let said = reason_from_reply(&format!("未推送原因：遠端拒絕了{code}，等人處理")).unwrap();
            assert_eq!(said, "遠端拒絕了（長字串略），等人處理");
        }
        let plain = "origin/keep-the-records-for-review 多 5 筆（2026-12-22 起），memory/conversation-log.jsonl 也在 31cf2ab 裡";
        assert_eq!(reason_from_reply(&format!("未推送原因：{plain}")).as_deref(), Some(plain));
    }

    // --- kage's own push ----------------------------------------------------

    /// Install `script` as the repository's pre-push hook.
    fn pre_push_hook(repo: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let hooks = repo.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        git(repo, &["config", "--local", "core.hooksPath", hooks.to_str().unwrap()]);
        let hook = hooks.join("pre-push");
        std::fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn on_remote(tmp: &TempDir) -> String {
        git(&tmp.path().join("remote.git"), &["rev-list", "--count", "main"])
    }

    #[tokio::test]
    async fn the_push_sends_what_is_only_here() {
        let (tmp, repo) = pushed_repo();
        commit(&repo, "second", NOW - HOUR);
        commit(&repo, "third", NOW);
        assert_eq!(push(&repo).await, Pushed::Done(2));
        assert_eq!(on_remote(&tmp), "3");
        assert_eq!(inspect(&repo).await, PushState::InSync);
        // Nothing left: a second call sends nothing.
        assert_eq!(push(&repo).await, Pushed::NotTried);
    }

    #[tokio::test]
    async fn nothing_is_tried_without_a_destination_or_against_a_remote_that_moved_on() {
        let (tmp, repo) = pushed_repo();
        remote_gains_a_commit(&tmp, &repo);
        commit(&repo, "here", NOW);
        assert_eq!(push(&repo).await, Pushed::NotTried, "a plain push would be refused");
        assert_eq!(on_remote(&tmp), "2", "and the remote is as it was");

        let (tmp, repo) = pushed_repo();
        git(&repo, &["switch", "--quiet", "-c", "topic"]);
        commit(&repo, "on-topic", NOW);
        assert_eq!(push(&repo).await, Pushed::NotTried, "no destination for this branch");
        assert_eq!(git(&tmp.path().join("remote.git"), &["branch", "--list", "topic"]), "");
    }

    /// The repository's hooks run, and what git says is quoted without the
    /// login of the remote's address.
    #[tokio::test]
    async fn a_refused_push_says_why_without_the_login() {
        let (tmp, repo) = pushed_repo();
        commit(&repo, "second", NOW);
        pre_push_hook(
            &repo,
            // Build the fake credential at compile time so source scans stay meaningful.
            concat!("echo \"fatal: unable to access 'https://someone:", "hunter2@example.invalid/x.git': refused\" >&2\nexit 1"),
        );
        let Pushed::Failed(why) = push(&repo).await else { panic!("the hook refuses the push") };
        assert!(why.contains("example.invalid") && why.contains("refused"), "{why}");
        assert!(!why.contains("hunter2") && !why.contains("someone"), "{why}");
        assert_eq!(on_remote(&tmp), "1", "nothing was sent");
        // Tried once a night: the next call tries again and still reports.
        assert!(matches!(push(&repo).await, Pushed::Failed(_)));
    }

    #[tokio::test]
    async fn a_key_in_an_outgoing_commit_holds_the_push_back() {
        let token = ["gh", "p_", &"a".repeat(36)].concat();
        let (tmp, repo) = pushed_repo();
        commit(&repo, "plain", NOW - HOUR);
        std::fs::write(repo.join("筆記.md"), format!("line\ntoken {token}\n")).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "--quiet", "-m", "note"]);
        assert_eq!(push(&repo).await, Pushed::Withheld(vec!["筆記.md".to_string()]));
        assert_eq!(on_remote(&tmp), "1", "nothing was sent, not even the plain commit before it");

        // Taking the line out in a later commit does not take it out of the
        // commits that would be sent.
        std::fs::write(repo.join("筆記.md"), "line\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "--quiet", "-m", "remove"]);
        assert_eq!(push(&repo).await, Pushed::Withheld(vec!["筆記.md".to_string()]));
        assert_eq!(on_remote(&tmp), "1");
    }

    /// Only what is about to be sent is read: a key-shaped line that is
    /// already on the remote does not hold later pushes back.
    #[tokio::test]
    async fn a_key_already_on_the_remote_does_not_hold_later_pushes_back() {
        let token = ["gh", "p_", &"a".repeat(36)].concat();
        let (tmp, repo) = pushed_repo();
        std::fs::write(repo.join("old.md"), format!("{token}\n")).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "--quiet", "-m", "old"]);
        git(&repo, &["push", "--quiet"]);
        commit(&repo, "next", NOW);
        assert_eq!(push(&repo).await, Pushed::Done(1));
        assert_eq!(on_remote(&tmp), "3");
    }

    #[test]
    fn only_added_lines_of_a_patch_are_read_for_keys() {
        let token = ["gh", "p_", &"a".repeat(36)].concat();
        let patch = |body: &str| {
            format!("diff --git a/a.md b/a.md\n--- a/a.md\n+++ b/a.md\n@@ -1,2 +1,2 @@\n{body}\ndiff --git a/b.md b/b.md\n--- a/b.md\n+++ b/b.md\n@@ -1 +1 @@\n+fine\n")
        };
        assert_eq!(key_files_in_patch(&patch(&format!("+{token}"))), vec!["a.md"]);
        assert_eq!(key_files_in_patch(&patch(&format!("-{token}"))), Vec::<String>::new(), "a removed line");
        assert_eq!(key_files_in_patch(&patch(&format!(" {token}"))), Vec::<String>::new(), "an unchanged line");
        // An added line that itself starts with `++ ` is still an added line.
        assert_eq!(key_files_in_patch(&patch(&format!("+++ {token}"))), vec!["a.md"]);
        assert_eq!(key_files_in_patch(&patch(&format!("+{token}\n+again {token}"))), vec!["a.md"], "named once");
    }

    #[tokio::test]
    async fn what_kage_could_not_push_is_a_problem_and_says_why() {
        let (_tmp, repo) = pushed_repo();
        commit(&repo, "fresh", NOW - HOUR);
        let state = inspect(&repo).await;

        let failed = finding(&state, Turn::NotAsked, &Pushed::Failed("the remote hung up".into()), NOW).unwrap();
        assert!(failed.problem && failed.note.contains("kage 推送失敗：the remote hung up"), "{failed:?}");
        assert!(!failed.note.contains("沒有整理回合負責推送"), "kage tried, so nobody else is named: {failed:?}");

        let files: Vec<String> = (1..=5).map(|n| format!("f{n}.md")).collect();
        let withheld = finding(&state, Turn::Asked(None), &Pushed::Withheld(files), NOW).unwrap();
        assert!(withheld.problem, "{withheld:?}");
        assert!(withheld.note.contains("像金鑰") && withheld.note.contains("f1.md、f2.md、f3.md 等 5 個檔"), "{withheld:?}");
        assert!(!withheld.note.contains("f4.md"), "{withheld:?}");

        // 2030-03-17 17:46:40 UTC is already the 18th where the report is read.
        let hold = Hold { since: DateTime::from_timestamp(NOW, 0).unwrap(), reason: "it quotes a private letter".into(), branch: None };
        let held = finding(&state, Turn::Held(&hold), &Pushed::NotTried, NOW).unwrap();
        assert!(held.problem, "{held:?}");
        assert!(held.note.contains("先不要推（03/18 起）：「it quotes a private letter」"), "{held:?}");

        // Unchanged: nobody tried, nobody was asked, and the commit is fresh.
        let quiet = finding(&state, Turn::NotAsked, &Pushed::NotTried, NOW).unwrap();
        assert!(!quiet.problem && quiet.note.contains("沒有整理回合負責推送"), "{quiet:?}");
    }

    #[test]
    fn a_request_to_hold_is_kept_with_the_repo() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("before");
        std::fs::create_dir(&repo).unwrap();
        assert_eq!(load_hold(&repo), None);
        store_hold(&repo, None).unwrap();
        let hold = Hold { since: DateTime::from_timestamp(NOW, 0).unwrap(), reason: "waiting for an answer".into(), branch: Some("main".into()) };
        store_hold(&repo, Some(&hold)).unwrap();
        assert_eq!(load_hold(&repo), Some(hold.clone()));
        assert!(repo_files::is_scratch(repo_files::PUSH_HOLD.rel), "never committed, never a change");

        // The agent's folder is renamed: the request is where the repo is.
        let moved = dir.path().join("after");
        std::fs::rename(&repo, &moved).unwrap();
        assert_eq!(load_hold(&moved), Some(hold.clone()));

        // Cut short or otherwise unreadable: still a request in force, on no
        // branch in particular — never "none".
        let path = repo_files::PUSH_HOLD.path(&moved);
        for broken in ["not json", "", "{\"since\":\"2030-03-17T17:46:40Z\",\"rea"] {
            std::fs::write(&path, broken).unwrap();
            let read = load_hold(&moved).expect("a broken record is not read as no request");
            assert_eq!((read.reason.as_str(), read.branch.as_deref()), (UNREADABLE_HOLD, None), "{broken:?}");
            assert_eq!(load_hold(&moved), Some(read), "and reads the same every time");
        }

        // A link put in its place is neither read nor written through.
        let elsewhere = dir.path().join("elsewhere.json");
        std::fs::write(&elsewhere, serde_json::to_string(&hold).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        assert_eq!(load_hold(&moved), None);
        let newer = Hold { reason: "another reason".into(), ..hold.clone() };
        store_hold(&moved, Some(&newer)).unwrap();
        assert_eq!(load_hold(&moved), Some(newer));
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), serde_json::to_string(&hold).unwrap());

        store_hold(&moved, None).unwrap();
        assert_eq!(load_hold(&moved), None);
        assert!(!path.exists());
    }

    /// The file sits where anything working in the repo can write it; what is
    /// read from it is quoted to the owner and to the next turn.
    #[test]
    fn a_stored_reason_is_made_fit_to_quote_when_read() {
        let dir = tempdir().unwrap();
        let since = DateTime::from_timestamp(NOW, 0).unwrap();
        let key = ["gh", "p_", &"a".repeat(36)].concat();
        let written = Hold { since, reason: format!("see {key}"), branch: None };
        std::fs::create_dir_all(repo_files::PUSH_HOLD.path(dir.path()).parent().unwrap()).unwrap();
        std::fs::write(repo_files::PUSH_HOLD.path(dir.path()), serde_json::to_string(&written).unwrap()).unwrap();
        let read = load_hold(dir.path()).expect("readable");
        assert!(!read.reason.contains(&key) && read.reason.contains("金鑰"), "{read:?}");

        let lines = Hold { since, reason: format!("first line\n== a heading ==\n{}", "long ".repeat(100)), branch: None };
        std::fs::write(repo_files::PUSH_HOLD.path(dir.path()), serde_json::to_string(&lines).unwrap()).unwrap();
        let read = load_hold(dir.path()).expect("readable");
        assert!(!read.reason.contains('\n'), "{read:?}");
        assert!(read.reason.chars().count() <= REASON_MAX_CHARS + 1, "{read:?}");
    }

    #[test]
    fn a_hold_lasts_until_a_turn_says_the_commits_can_go() {
        let now = DateTime::from_timestamp(NOW, 0).unwrap();
        let earlier = now - chrono::TimeDelta::days(3);
        let kept = Hold { since: earlier, reason: "first reason".into(), branch: Some("main".into()) };
        let on = |branch: &str| Some(branch.to_string());

        // Asked tonight for the first time: counted from tonight, about the
        // branch checked out now.
        assert_eq!(
            hold_after(None, Some("why"), true, now, Some("main")),
            Some(Hold { since: now, reason: "why".into(), branch: on("main") })
        );
        // Repeated: the reason and the branch follow the turn, the day stays
        // the first one.
        assert_eq!(
            hold_after(Some(&kept), Some("newer reason"), true, now, Some("topic")),
            Some(Hold { since: earlier, reason: "newer reason".into(), branch: on("topic") })
        );
        // Whatever kind of turn says it, it is obeyed.
        assert_eq!(hold_after(None, Some("why"), false, now, None).map(|h| (h.since, h.branch)), Some((now, None)));
        // A turn that says the commits can go ends it.
        assert_eq!(hold_after(Some(&kept), None, true, now, Some("main")), None);
        // Asked for both in one reply: the commits stay.
        assert_eq!(hold_after(Some(&kept), Some("why"), true, now, Some("main")).map(|h| h.since), Some(earlier));
        // Silence: as it was, whatever is checked out tonight.
        assert_eq!(hold_after(Some(&kept), None, false, now, Some("topic")), Some(kept));
        assert_eq!(hold_after(None, None, false, now, Some("main")), None);
        assert_eq!(hold_after(None, None, true, now, Some("main")), None);
    }

    #[tokio::test]
    async fn a_hold_is_spent_only_when_its_own_branch_is_known_to_be_on_the_remote() {
        let (_tmp, repo) = pushed_repo();
        let on = |branch: &str| Hold {
            since: DateTime::from_timestamp(NOW, 0).unwrap(),
            reason: "why".into(),
            branch: Some(branch.to_string()),
        };
        assert!(hold_is_spent(&repo, &on("main")).await);
        assert!(!hold_is_spent(&repo, &on("topic")).await, "made on a branch that is not checked out");
        assert!(!hold_is_spent(&repo, &Hold { branch: None, ..on("main") }).await, "made off any branch");

        commit(&repo, "only-here", NOW);
        assert!(!hold_is_spent(&repo, &on("main")).await, "a commit is still only here");
        git(&repo, &["push", "--quiet"]);
        assert!(hold_is_spent(&repo, &on("main")).await);

        git(&repo, &["remote", "remove", "origin"]);
        assert!(!hold_is_spent(&repo, &on("main")).await, "no remote to compare with");
    }

    /// The branch pushes to a second remote. The held commits being on the
    /// first one does not end the request: kage's push would go to the second.
    #[tokio::test]
    async fn a_hold_is_spent_where_the_push_goes_not_where_the_report_looks() {
        let (tmp, repo) = pushed_repo();
        git(tmp.path(), &["init", "--quiet", "--bare", "-b", "main", "backup.git"]);
        git(&repo, &["remote", "add", "backup", "../backup.git"]);
        git(&repo, &["push", "--quiet", "backup", "main"]);
        git(&repo, &["config", "--local", "push.default", "current"]);
        git(&repo, &["config", "--local", "branch.main.pushRemote", "backup"]);
        let hold = Hold { since: DateTime::from_timestamp(NOW, 0).unwrap(), reason: "why".into(), branch: Some("main".into()) };
        commit(&repo, "held", NOW);
        git(&repo, &["push", "--quiet", "origin", "main"]);
        assert_eq!(inspect(&repo).await, PushState::InSync, "the report looks at origin");

        assert!(!hold_is_spent(&repo, &hold).await, "the second remote does not have it");

        git(&repo, &["push", "--quiet", "backup", "main"]);
        assert!(hold_is_spent(&repo, &hold).await);
    }

    /// A repository set to send tags along with a push: kage's push sends
    /// the branch only.
    #[tokio::test]
    async fn no_tag_rides_along_with_the_push() {
        let (tmp, repo) = pushed_repo();
        commit(&repo, "next", NOW);
        git(&repo, &["tag", "-a", "noted", "-m", "a note on the tag"]);
        git(&repo, &["config", "--local", "push.followTags", "true"]);

        assert_eq!(push(&repo).await, Pushed::Done(1));

        assert_eq!(on_remote(&tmp), "2");
        assert_eq!(git(&tmp.path().join("remote.git"), &["tag", "--list"]), "", "the tag stayed here");
    }

    /// A file git takes for binary is read for keys like any other.
    #[tokio::test]
    async fn a_key_in_a_file_git_takes_for_binary_withholds_the_push() {
        let token = ["gh", "p_", &"a".repeat(36)].concat();
        let (tmp, repo) = pushed_repo();
        let mut bytes = b"\0\0\x01 not text\n".to_vec();
        bytes.extend_from_slice(format!("{token}\n").as_bytes());
        bytes.extend_from_slice(b"\0\xff");
        std::fs::write(repo.join("blob.bin"), bytes).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "--quiet", "-m", "blob"]);

        assert_eq!(push(&repo).await, Pushed::Withheld(vec!["blob.bin".to_string()]));
        assert_eq!(on_remote(&tmp), "1");
    }

    /// A line too long to take in at once arrives in pieces; the pieces after
    /// the first are read as what the first one was.
    #[test]
    fn a_line_read_in_pieces_keeps_what_its_first_piece_said_it_was() {
        let token = ["gh", "p_", &"a".repeat(36)].concat();
        let read = |mark: &str| {
            let mut keys = PatchKeys::default();
            for piece in [
                "diff --git a/a.md b/a.md\n".to_string(),
                "--- a/a.md\n".to_string(),
                "+++ b/a.md\n".to_string(),
                "@@ -1 +1 @@\n".to_string(),
                format!("{mark}a long run without a line end "),
                "that goes on ".to_string(),
                format!("{token}\n"),
                "+fine\n".to_string(),
            ] {
                keys.piece(piece.as_bytes());
            }
            keys.files
        };
        assert_eq!(read("+"), vec!["a.md"]);
        assert_eq!(read(" "), Vec::<String>::new(), "an unchanged line");
        assert_eq!(read("-"), Vec::<String>::new(), "a removed line");
    }

    /// The cut of a long line can fall inside a key — in the first piece or a
    /// later one. It is still seen whole.
    #[test]
    fn a_key_lying_across_the_cut_of_a_long_line_is_still_seen() {
        let token = ["gh", "p_", &"a".repeat(36)].concat();
        let (front, back) = token.split_at(7);
        let read = |pieces: &[String]| {
            let mut keys = PatchKeys::default();
            for piece in ["diff --git a/a.md b/a.md\n", "--- a/a.md\n", "+++ b/a.md\n", "@@ -1 +1 @@\n"] {
                keys.piece(piece.as_bytes());
            }
            for piece in pieces {
                keys.piece(piece.as_bytes());
            }
            keys.files
        };
        assert_eq!(read(&[format!("+a long run {front}"), format!("{back} and more\n")]), vec!["a.md"]);
        assert_eq!(
            read(&["+a long run ".to_string(), format!("that goes on {front}"), format!("{back}\n")]),
            vec!["a.md"],
            "across a later cut"
        );
        assert_eq!(read(&[format!(" a long run {front}"), format!("{back}\n")]), Vec::<String>::new(), "an unchanged line");
        // Two halves on different lines are not a key.
        assert_eq!(read(&[format!("+one {front}\n"), format!("+{back}\n")]), Vec::<String>::new());
    }

    /// A folder inside another repository's work tree is not pushed from:
    /// the commits there belong to that repository.
    #[tokio::test]
    async fn a_folder_inside_another_repository_is_not_pushed_from() {
        let (tmp, repo) = pushed_repo();
        std::fs::create_dir(repo.join("inner")).unwrap();
        commit(&repo, "next", NOW);

        assert_eq!(push(&repo.join("inner")).await, Pushed::NotTried);
        assert_eq!(on_remote(&tmp), "1");
        assert_eq!(push(&repo).await, Pushed::Done(1), "from its own top folder it goes out");
    }

    /// The report compares with one remote; kage's push may go to another.
    /// A push that did not go through is reported whatever the comparison says.
    #[test]
    fn a_push_that_did_not_go_through_is_reported_even_when_the_remote_looked_at_is_in_step() {
        for state in [PushState::InSync, PushState::NotApplicable] {
            let failed = finding(&state, Turn::NotAsked, &Pushed::Failed("the remote hung up".into()), NOW).unwrap();
            assert!(failed.problem && failed.note.contains("kage 推送失敗：the remote hung up"), "{failed:?}");
            let withheld = finding(&state, Turn::Asked(None), &Pushed::Withheld(vec!["f1.md".into()]), NOW).unwrap();
            assert!(withheld.problem && withheld.note.contains("像金鑰") && withheld.note.contains("f1.md"), "{withheld:?}");
            assert_eq!(finding(&state, Turn::Asked(None), &Pushed::Done(2), NOW), None);
            assert_eq!(finding(&state, Turn::NotAsked, &Pushed::NotTried, NOW), None);
        }
    }

    /// A repository set up to push every matching branch: only the branch
    /// that is checked out — the one whose commits were read — goes out.
    #[tokio::test]
    async fn only_the_branch_checked_out_is_pushed() {
        let token = ["gh", "p_", &"a".repeat(36)].concat();
        let (_tmp, repo) = pushed_repo();
        git(&repo, &["checkout", "--quiet", "-b", "topic"]);
        commit(&repo, "on-topic", NOW);
        git(&repo, &["push", "--quiet", "-u", "origin", "topic"]);
        std::fs::write(repo.join("pasted.md"), format!("{token}\n")).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "--quiet", "-m", "pasted"]);
        git(&repo, &["checkout", "--quiet", "main"]);
        commit(&repo, "on-main", NOW);
        git(&repo, &["config", "--local", "push.default", "matching"]);

        assert_eq!(push(&repo).await, Pushed::Done(1));

        assert_eq!(git(&repo, &["rev-list", "--count", "origin/main..main"]), "0");
        assert_eq!(git(&repo, &["rev-list", "--count", "origin/topic..topic"]), "1", "the other branch stayed here");
    }

    /// A merge whose result has a line neither side had (typed in while
    /// resolving) is read like any other outgoing commit.
    #[tokio::test]
    async fn a_key_added_by_a_merge_itself_withholds_the_push() {
        let token = ["gh", "p_", &"a".repeat(36)].concat();
        let (tmp, repo) = pushed_repo();
        git(&repo, &["checkout", "--quiet", "-b", "side"]);
        commit(&repo, "on-side", NOW);
        git(&repo, &["checkout", "--quiet", "main"]);
        commit(&repo, "on-main", NOW);
        git(&repo, &["merge", "--quiet", "--no-ff", "--no-commit", "side"]);
        std::fs::write(repo.join("first"), format!("first\n{token}\n")).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "--quiet", "-m", "merge side"]);

        assert_eq!(push(&repo).await, Pushed::Withheld(vec!["first".to_string()]));
        assert_eq!(on_remote(&tmp), "1");
    }

    #[test]
    fn in_a_merge_listing_only_lines_no_parent_had_are_read_for_keys() {
        let token = ["gh", "p_", &"a".repeat(36)].concat();
        let patch = |body: &str| {
            format!("diff --cc a.md\nindex 1111111,2222222..3333333\n--- a/a.md\n+++ b/a.md\n@@@ -1,2 -1,2 +1,3 @@@\n  kept\n{body}\ndiff --git a/b.md b/b.md\n--- a/b.md\n+++ b/b.md\n@@ -1 +1 @@\n+fine\n")
        };
        assert_eq!(key_files_in_patch(&patch(&format!("++{token}"))), vec!["a.md"]);
        assert_eq!(key_files_in_patch(&patch(&format!("+ {token}"))), Vec::<String>::new(), "one parent had it");
        assert_eq!(key_files_in_patch(&patch(&format!(" +{token}"))), Vec::<String>::new(), "the other parent had it");
        assert_eq!(key_files_in_patch(&patch(&format!("--{token}"))), Vec::<String>::new(), "a removed line");
        // The file after the merge's is read as an ordinary patch again.
        let after = format!("diff --cc a.md\n--- a/a.md\n+++ b/a.md\n@@@ -1 -1 +1 @@@\n  kept\ndiff --git a/b.md b/b.md\n--- a/b.md\n+++ b/b.md\n@@ -1 +1 @@\n+{token}\n");
        assert_eq!(key_files_in_patch(&after), vec!["b.md"]);
    }

    #[test]
    fn the_note_about_a_hold_says_when_why_and_how_to_keep_or_end_it() {
        let hold = Hold { since: DateTime::from_timestamp(NOW, 0).unwrap(), reason: "waiting for an answer".into(), branch: Some("main".into()) };
        let note = hold_note(&hold);
        assert!(note.contains("03/18") && note.contains("「waiting for an answer」"), "{note}");
        assert!(note.contains(&format!("「{HOLD_LABEL}：」")), "the line that renews it: {note}");
        assert!(note.contains(&format!("「{RELEASE_LABEL}：」")), "the line that ends it: {note}");
        assert!(note.contains("什麼都不寫也會繼續暫緩"), "silence keeps it: {note}");
    }

    #[test]
    fn the_hold_line_is_read_like_the_reason_and_they_do_not_mix() {
        let reply = "整理好了。\n- **先不要推：** it quotes a private letter\n";
        assert_eq!(hold_from_reply(reply).as_deref(), Some("it quotes a private letter"));
        assert_eq!(reason_from_reply(reply), None);
        assert_eq!(hold_from_reply("未推送原因：the remote refused it"), None);
        assert_eq!(hold_from_reply("都推上去了"), None);
        assert_eq!(hold_from_reply("我先不要推：這行不算"), None);
        assert_eq!(hold_from_reply("可以推了：the answer came"), None);
        assert_eq!(release_from_reply("整理好了。\n- **可以推了**：the answer came").as_deref(), Some("the answer came"));
        assert_eq!(release_from_reply(reply), None);
        assert_eq!(release_from_reply("我覺得可以推了：這行不算"), None);
        assert_eq!(release_from_reply("可以推了"), None, "the line gives a reason");
        let token = ["gh", "p_", &"a".repeat(36)].concat();
        assert!(!hold_from_reply(&format!("先不要推：{token}")).unwrap().contains(&token));
    }
}
