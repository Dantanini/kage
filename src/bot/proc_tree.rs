
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// Parent pid of every live process, read from `/proc/*/stat`.
fn parent_map() -> HashMap<u32, u32> {
    let mut map = HashMap::new();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return map;
    };
    for entry in dir.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            if let Some(ppid) = parse_ppid(&stat) {
                map.insert(pid, ppid);
            }
        }
    }
    map
}

/// The 4th field of `/proc/<pid>/stat`. The 2nd field is `(comm)` and may
/// itself contain spaces and parentheses, so split after the LAST `)`.
pub(crate) fn parse_ppid(stat: &str) -> Option<u32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut fields = rest.split_whitespace();
    let _state = fields.next()?;
    fields.next()?.parse().ok()
}

/// Every descendant of `root` (not including `root`), from a parent map.
pub(crate) fn descendants_in(root: u32, parents: &HashMap<u32, u32>) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, &ppid) in parents {
        children.entry(ppid).or_default().push(pid);
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = vec![root];
    while let Some(p) = stack.pop() {
        if let Some(kids) = children.get(&p) {
            for &k in kids {
                if k != root && seen.insert(k) {
                    out.push(k);
                    stack.push(k);
                }
            }
        }
    }
    out
}

/// Live descendants of `root`.
pub fn descendants(root: u32) -> Vec<u32> {
    descendants_in(root, &parent_map())
}

fn signal(pid: u32, sig: libc::c_int) {
    // SAFETY: kill(2) with a positive pid only signals that process; an
    // already-gone pid returns ESRCH, which is exactly "nothing to do".
    unsafe {
        libc::kill(pid as libc::pid_t, sig);
    }
}

/// SIGKILL `root` and every process under it.
///
/// Freezes `root` first (SIGSTOP) so it cannot start new children between
/// the walk and the kill, then takes the tree and kills it. The walk runs
/// twice because a child mid-`fork` during the first pass shows up only in
/// the second. Descendants are collected BEFORE `root` dies: once it dies
/// they are re-parented and the link back to it is lost.
pub fn kill_tree(root: u32) -> usize {
    signal(root, libc::SIGSTOP);
    let mut killed: HashSet<u32> = HashSet::new();
    for _ in 0..2 {
        for pid in descendants(root) {
            signal(pid, libc::SIGSTOP);
        }
        for pid in descendants(root) {
            if killed.insert(pid) {
                signal(pid, libc::SIGKILL);
            }
        }
    }
    signal(root, libc::SIGKILL);
    killed.len()
}

/// Field 22 (`starttime`) of `/proc/<pid>/stat` — with the pid, an identity
/// that survives pid reuse.
pub(crate) fn parse_starttime(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

fn starttime_of(pid: u32) -> Option<u64> {
    parse_starttime(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// Kill processes seen earlier under the CLI, but only if the pid still
/// belongs to the same process (start time unchanged).
fn kill_seen(seen: &HashMap<u32, u64>) -> usize {
    let mut n = 0;
    for (&pid, &start) in seen {
        if starttime_of(pid) == Some(start) {
            signal(pid, libc::SIGKILL);
            n += 1;
        }
    }
    n
}

/// `pipe:[inode]` of one of OUR fds — the identity a writer elsewhere shares.
fn pipe_id_of_fd(fd: std::os::fd::RawFd) -> Option<std::path::PathBuf> {
    let link = std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()?;
    link.to_string_lossy().starts_with("pipe:").then_some(link)
}

/// Kill every other process that still has one of `pipes` open — the tools
/// that keep the CLI's output from reaching EOF. Catches what the snapshots
/// missed: a tool started and orphaned between two ticks (review round 2).
fn kill_pipe_holders(pipes: &[std::path::PathBuf]) -> usize {
    if pipes.is_empty() {
        return 0;
    }
    let me = std::process::id();
    let mut n = 0;
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return 0;
    };
    for entry in dir.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid == me {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        let holds = fds
            .flatten()
            .any(|fd| std::fs::read_link(fd.path()).map(|l| pipes.contains(&l)).unwrap_or(false));
        if holds {
            signal(pid, libc::SIGKILL);
            n += 1;
        }
    }
    n
}

/// How often the CLI's descendants are recorded while it runs.
const SNAPSHOT_EVERY: Duration = Duration::from_secs(1);

/// Wait for `child` with a deadline; on the deadline, kill its whole tree.
///
/// The one place every spawn-per-call dispatcher waits on its CLI (vendor
/// contract `Vendor::timeout_stop`). `Err(())` = timed out and killed.
///
/// **Keeps ownership of `child` across the deadline on purpose.** The first
/// version wrapped `child.wait_with_output()` in a timeout; on the deadline
/// that future — and the child inside it — was dropped *before* the tree
/// walk, `kill_on_drop` killed the CLI, its children were re-parented to
/// init, and the walk found nothing (caught by
/// `timeout_kills_a_grandchild_in_its_own_session`).
///
/// **One deadline covers exiting AND draining the pipes** (review round 1):
/// a CLI can exit while a background tool it started still holds stdout, and
/// reading to EOF would then wait on that tool forever. Once the CLI has
/// exited its children are re-parented and the tree walk cannot find them,
/// so their pids (with start times) are recorded every second while it runs
/// and those are what gets killed.
struct OutputActivity {
    mode: crate::bot::vendor::BatchActivity,
    pending: Vec<u8>,
    subagents: crate::bot::claude_stream::SubagentTracker,
    changed: Option<bool>,
}
impl OutputActivity {
    fn new(mode: crate::bot::vendor::BatchActivity) -> Self {
        Self { mode, pending: Vec::new(), subagents: Default::default(), changed: None }
    }
    /// Whether subagents started or all finished since the last call.
    fn background_change(&mut self) -> Option<bool> {
        self.changed.take()
    }
    fn feed(&mut self, bytes: &[u8]) -> bool {
        use crate::bot::vendor::BatchActivity;
        match self.mode {
            BatchActivity::Stdout => bytes.iter().any(|b| !b.is_ascii_whitespace()),
            BatchActivity::NotApplicable(_) => false,
            BatchActivity::ClaudeEvents => {
                self.pending.extend_from_slice(bytes);
                let mut active=false;
                while let Some(end)=self.pending.iter().position(|b| *b==b'\n') {
                    let line:Vec<u8>=self.pending.drain(..=end).collect();
                    let text=String::from_utf8_lossy(&line);
                    active |= crate::bot::claude_stream::is_activity(&text);
                    if let Some(running) = self.subagents.observe_change(&text) {
                        self.changed = Some(running);
                    }
                    if let Ok(v)=serde_json::from_slice::<serde_json::Value>(&line) {
                        active |= matches!(v.get("type").and_then(|t|t.as_str()),Some("assistant"|"user"))
                            && v.pointer("/message/content").and_then(|a|a.as_array()).is_some_and(|a|a.iter().any(|b|
                                matches!(b.get("type").and_then(|t|t.as_str()),Some("text"|"thinking"|"tool_use"|"tool_result"))));
                    }
                }
                // A malformed or very large unterminated record is not
                // evidence of progress and must not grow another unbounded copy.
                if self.pending.len()>1024*1024 { self.pending.clear(); }
                active
            }
        }
    }
}

pub async fn wait_or_kill_tree(
    mut child: tokio::process::Child,
    limit: Duration,
    who: &str,
    tee: Option<crate::bot::partial_output::Tee>,
    activity: crate::bot::vendor::BatchActivity,
) -> Result<std::io::Result<std::process::Output>, ()> {
    use tokio::io::AsyncReadExt;
    let budget = crate::bot::turn_control::Budget::new(limit);
    let pid = child.id();
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let pipes: Vec<std::path::PathBuf> = {
        use std::os::fd::AsRawFd;
        [
            out_pipe.as_ref().map(|p| p.as_raw_fd()),
            err_pipe.as_ref().map(|p| p.as_raw_fd()),
        ]
        .into_iter()
        .flatten()
        .filter_map(pipe_id_of_fd)
        .collect()
    };
    use crate::bot::partial_output::Pipe;
    let out_control = budget.control.clone();
    let out_tee = tee.clone();
    let mut out_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut progress=OutputActivity::new(activity);
        if let Some(p) = out_pipe.as_mut() {
            let mut chunk = [0u8; 8192];
            while let Ok(n) = p.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                if progress.feed(&chunk[..n]) {
                    if let Some(c) = &out_control { c.activity(); }
                }
                if let Some(running) = progress.background_change() {
                    if let Some(c) = &out_control { c.background(running); }
                }
                if let Some(t) = &out_tee {
                    t(Pipe::Out, &chunk[..n]);
                }
                buf.extend_from_slice(&chunk[..n]);
            }
        }
        buf
    });
    let err_tee = tee;
    let mut err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(p) = err_pipe.as_mut() {
            let mut chunk = [0u8; 8192];
            while let Ok(n) = p.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                if let Some(t) = &err_tee {
                    t(Pipe::Err, &chunk[..n]);
                }
                buf.extend_from_slice(&chunk[..n]);
            }
        }
        buf
    });
    let finished = async {
        let status = child.wait().await;
        let stdout = (&mut out_task).await.unwrap_or_default();
        let stderr = (&mut err_task).await.unwrap_or_default();
        status.map(|status| std::process::Output { status, stdout, stderr })
    };
    tokio::select! {
        result = finished => Ok(result),
        _ = watch_process(pid, pipes, &budget) => {
            let _ = child.wait().await;
            out_task.abort(); err_task.abort();
            tracing::warn!(target: "kage::dispatch", agent = %who, "turn stopped; process tree cleaned up");
            Err(())
        }
    }
}

/// Pipe identities captured before moving streams to a parser.
pub fn child_pipes(child: &tokio::process::Child) -> Vec<std::path::PathBuf> {
    use std::os::fd::AsRawFd;
    [child.stdout.as_ref().map(|p| p.as_raw_fd()), child.stderr.as_ref().map(|p| p.as_raw_fd())]
        .into_iter().flatten().filter_map(pipe_id_of_fd).collect()
}

/// Monitor the CLI's descendants while a parser/waiter owns its streams.
/// Only changing descendant CPU/I/O or a newly observed tool is activity;
/// the CLI's own periodic polling and merely existing PIDs are not.
pub async fn watch_process(pid: Option<u32>, pipes: Vec<std::path::PathBuf>, budget: &crate::bot::turn_control::Budget) {
    let identity = pid.and_then(starttime_of);
    let mut seen = HashMap::new();
    let mut counters = HashMap::new();
    loop {
        if let Some(root) = pid.filter(|p| starttime_of(*p) == identity && identity.is_some()) {
            for d in descendants(root) {
                if let Ok(stat) = std::fs::read_to_string(format!("/proc/{d}/stat")) {
                    if let Some(st) = parse_starttime(&stat) {
                        let first = seen.insert(d, st).is_none();
                        let rest: Vec<_> = stat[stat.rfind(')').unwrap() + 1..].split_whitespace().collect();
                        let cpu = rest.get(11).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0)
                            + rest.get(12).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                        let io = std::fs::read_to_string(format!("/proc/{d}/io")).unwrap_or_default();
                        let now = (st, cpu, io);
                        let changed = counters.insert(d, now.clone()).is_some_and(|old| old != now);
                        if first || changed { budget.activity(); }
                    }
                }
            }
        }
        tokio::select! {
            _ = budget.stopped() => break,
            _ = tokio::time::sleep(SNAPSHOT_EVERY) => {}
        }
    }
    if let Some(root) = pid.filter(|p| starttime_of(*p) == identity && identity.is_some()) { kill_tree(root); }
    kill_seen(&seen);
    kill_pipe_holders(&pipes);
}

#[cfg(test)]
mod tests {
    #[test]
    fn batch_activity_distinguishes_split_model_events_from_retries() {
        let mut decoder=super::OutputActivity::new(crate::bot::vendor::BatchActivity::ClaudeEvents);
        assert!(!decoder.feed(b"{\"type\":\"system\",\"sub"));
        assert!(!decoder.feed(b"type\":\"api_retry\"}\n"));
        assert!(!decoder.feed(b"{\"type\":\"assistant\",\"message\":{\"content\":[{"));
        assert!(decoder.feed(b"\"type\":\"text\",\"text\":\"work\"}]}}\n"));
        assert!(!decoder.feed(b"{\"type\":\"system\",\"subtype\":\"api_retry\"}\n"), "must not replay old model activity");
        assert!(decoder.feed(b"{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\"}]}}\n"));
    }
    #[test]
    fn batch_stream_reports_running_subagents_to_the_turn() {
        let mut d = super::OutputActivity::new(crate::bot::vendor::BatchActivity::ClaudeEvents);
        assert_eq!(d.background_change(), None);
        d.feed(b"{\"type\":\"system\",\"subtype\":\"task_started\",\"task_id\":\"a1\",\"task_type\":\"local_agent\"}\n");
        assert_eq!(d.background_change(), Some(true));
        assert_eq!(d.background_change(), None, "a change is reported once");
        d.feed(b"{\"type\":\"system\",\"subtype\":\"task_notification\",\"task_id\":\"a1\"}\n");
        assert_eq!(d.background_change(), Some(false));
        let mut other = super::OutputActivity::new(crate::bot::vendor::BatchActivity::Stdout);
        other.feed(b"{\"type\":\"system\",\"subtype\":\"task_started\",\"task_id\":\"a1\",\"task_type\":\"local_agent\"}\n");
        assert_eq!(other.background_change(), None, "only claude's stream carries subagent events");
    }

    #[test]
    fn the_batch_reader_hands_subagent_state_to_the_budget() {
        // Call-site guard: the decoder being right means nothing if the
        // reader never forwards what it found.
        let src = include_str!("proc_tree.rs");
        let prod = &src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap()];
        let code: String = strip_block_comments(prod).lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        let feed = ["progress.", "feed("].concat();
        let change = ["progress.", "background_change()"].concat();
        let report = ["c.", "background(running)"].concat();
        let at = code.find(&feed).expect("reader lost the decoder call");
        let rest = &code[at..];
        let ch = rest.find(&change).expect("reader never asks the decoder for subagent changes");
        assert!(rest[ch..].find(&report).expect("change never reaches the turn control") < 200);
    }

    fn strip_block_comments(src: &str) -> String {
        let (open, close) = (["/", "*"].concat(), ["*", "/"].concat());
        let mut out = String::new();
        let mut rest = src;
        while let Some(a) = rest.find(&open) {
            out.push_str(&rest[..a]);
            match rest[a..].find(&close) {
                Some(b) => rest = &rest[a + b + 2..],
                None => return out,
            }
        }
        out.push_str(rest);
        out
    }

    #[test]
    fn a_block_commented_call_does_not_satisfy_the_batch_guard() {
        let src = ["real();\n", "/", "* c.background(running); ", "*", "/\nmore();"].concat();
        let code = strip_block_comments(&src);
        assert!(!code.contains("background(running)"), "{code}");
        assert!(code.contains("real();") && code.contains("more();"));
    }

    use super::*;

    #[test]
    fn ppid_survives_a_comm_with_spaces_and_parens() {
        let stat = "4242 (weird ) name)) S 17 4242 4242 0 -1";
        assert_eq!(parse_ppid(stat), Some(17));
        assert_eq!(parse_ppid("1 (systemd) S 0 1 1"), Some(0));
        assert_eq!(parse_ppid("garbage"), None);
    }

    #[test]
    fn descendants_walk_the_whole_tree_not_just_children() {
        // 10 → 11 → 12 → 13 ; 10 → 14 ; 99 unrelated
        let parents: HashMap<u32, u32> =
            [(11, 10), (12, 11), (13, 12), (14, 10), (99, 1), (10, 1)].into_iter().collect();
        let mut d = descendants_in(10, &parents);
        d.sort();
        assert_eq!(d, vec![11, 12, 13, 14]);
    }

    fn alive(pid: u32) -> bool {
        // A zombie still has /proc/<pid>; check its state.
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(s) => !s[s.rfind(')').unwrap() + 1..].trim_start().starts_with('Z'),
            Err(_) => false,
        }
    }

    /// The incident shape: the CLI times out while a grandchild — started
    /// in its OWN session, like claude's Bash tool does — keeps working.
    #[tokio::test]
    async fn timeout_kills_a_grandchild_in_its_own_session() {
        let pidfile = std::env::temp_dir().join(format!("kage-proc-tree-{}", std::process::id()));
        let _ = std::fs::remove_file(&pidfile);
        let script = format!("setsid sh -c 'echo $$ > {}; exec sleep 600' & wait", pidfile.display());
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg(script).kill_on_drop(true);
        cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        let child = cmd.spawn().unwrap();
        // Let the grandchild write its pid.
        let mut grand = None;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Ok(s) = std::fs::read_to_string(&pidfile) {
                if let Ok(p) = s.trim().parse::<u32>() {
                    grand = Some(p);
                    break;
                }
            }
        }
        let grand = grand.expect("grandchild never started");
        assert!(alive(grand));
        let r = wait_or_kill_tree(child, Duration::from_millis(300), "test", None, crate::bot::vendor::BatchActivity::Stdout).await;
        assert!(r.is_err(), "must report the timeout");
        for _ in 0..40 {
            if !alive(grand) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _ = std::fs::remove_file(&pidfile);
        let still = alive(grand);
        if still {
            signal(grand, libc::SIGKILL);
        }
        assert!(!still, "grandchild {grand} survived the timeout");
    }

    #[test]
    fn starttime_is_field_22() {
        let stat = "7 (a) b) S 1 7 7 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 987654 0 0";
        assert_eq!(parse_starttime(stat), Some(987654));
    }

    /// Review round 1: the CLI exits on time but leaves a tool behind that
    /// still holds stdout. Waiting for EOF must not outlive the deadline,
    /// and that tool must be killed too.
    #[tokio::test]
    async fn a_tool_left_holding_stdout_after_the_cli_exits_is_bounded_and_killed() {
        let pidfile = std::env::temp_dir().join(format!("kage-proc-tree-left-{}", std::process::id()));
        let _ = std::fs::remove_file(&pidfile);
        let script = format!(
            "setsid sh -c 'echo $$ > {}; exec sleep 600' & sleep 1.6; echo done",
            pidfile.display()
        );
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg(script).kill_on_drop(true);
        cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        let child = cmd.spawn().unwrap();
        let started = std::time::Instant::now();
        let r = wait_or_kill_tree(child, Duration::from_secs(4), "test", None, crate::bot::vendor::BatchActivity::Stdout).await;
        let took = started.elapsed();
        assert!(r.is_err(), "held pipe past the deadline must count as a timeout");
        assert!(took < Duration::from_secs(8), "waited {took:?}");
        let grand: u32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        let _ = std::fs::remove_file(&pidfile);
        for _ in 0..40 {
            if !alive(grand) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let still = alive(grand);
        if still {
            signal(grand, libc::SIGKILL);
        }
        assert!(!still, "left-behind tool {grand} survived");
    }

    /// Review round 2: the tool is started and the CLI exits before the
    /// first snapshot, so only the pipe it holds can lead back to it.
    #[tokio::test]
    async fn a_tool_orphaned_before_any_snapshot_is_found_by_its_pipe() {
        let pidfile = std::env::temp_dir().join(format!("kage-proc-tree-fast-{}", std::process::id()));
        let _ = std::fs::remove_file(&pidfile);
        let script = format!("setsid sh -c 'echo $$ > {}; exec sleep 600' & exit 0", pidfile.display());
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg(script).kill_on_drop(true);
        cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        let child = cmd.spawn().unwrap();
        let r = wait_or_kill_tree(child, Duration::from_millis(800), "test", None, crate::bot::vendor::BatchActivity::Stdout).await;
        assert!(r.is_err());
        let mut grand = None;
        for _ in 0..20 {
            if let Some(p) = std::fs::read_to_string(&pidfile).ok().and_then(|s| s.trim().parse::<u32>().ok()) {
                grand = Some(p);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _ = std::fs::remove_file(&pidfile);
        let grand = grand.expect("tool never started");
        for _ in 0..40 {
            if !alive(grand) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let still = alive(grand);
        if still {
            signal(grand, libc::SIGKILL);
        }
        assert!(!still, "orphaned tool {grand} survived");
    }

    #[tokio::test]
    async fn output_before_a_timeout_reaches_the_partial_log() {
        let dir = std::env::temp_dir().join(format!("kage-pt-partial-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = crate::bot::partial_output::PartialLog::open_in(&dir, "tee1", "test").unwrap();
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg("echo 前半段已做; echo 工具輸出 >&2; sleep 600")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let child = cmd.spawn().unwrap();
        let r = wait_or_kill_tree(
            child,
            Duration::from_millis(700),
            "test",
            Some(crate::bot::partial_output::raw_tee(log.clone())),
            crate::bot::vendor::BatchActivity::Stdout,
        )
        .await;
        assert!(r.is_err(), "應該逾時");
        let s = std::fs::read_to_string(log.path()).unwrap();
        assert!(s.contains("前半段已做"), "{s}");
        assert!(s.contains("[stderr] 工具輸出"), "{s}");
    }

    #[tokio::test]
    async fn a_turn_that_finishes_in_time_is_untouched() {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg("echo hi");
        cmd.stdout(std::process::Stdio::piped());
        let child = cmd.spawn().unwrap();
        let out = wait_or_kill_tree(child, Duration::from_secs(10), "t", None, crate::bot::vendor::BatchActivity::Stdout).await.unwrap().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi");
    }
}
