
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// How long a delivered turn's log is kept.
pub const KEEP_OK: Duration = Duration::from_secs(7 * 24 * 3600);

/// Sweep at most this often (it is a directory scan).
const SWEEP_EVERY_SECS: i64 = 6 * 3600;

fn dir_cell() -> &'static OnceLock<PathBuf> {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    &DIR
}

/// Install the turns directory. Called once from `main`; later calls are
/// ignored. Without it nothing is written (tests, tools).
pub fn install(data_dir: &Path) -> bool {
    let dir = data_dir.join("turns");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(target: "kage::partial", error = %e, dir = %dir.display(), "turns dir not created — partial output disabled");
        return false;
    }
    let ok = dir_cell().set(dir.clone()).is_ok();
    sweep(&dir, std::time::SystemTime::now(), KEEP_OK);
    ok
}

/// The installed turns directory.
pub fn dir() -> Option<&'static Path> {
    dir_cell().get().map(|p| p.as_path())
}

/// File-name-safe form of a trace id.
fn safe(trace: &str) -> String {
    trace
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

/// Per-process dispatch counter: one trace can cover several dispatches (a
/// cron worklist runs every item under the job's trace; a transient retry
/// re-dispatches), and each must get its own file (review round 1).
static SEQ: AtomicU64 = AtomicU64::new(0);

/// Where dispatch number `seq` of `trace` writes, in `dir`.
pub fn partial_path_in(dir: &Path, trace: &str, seq: u64) -> PathBuf {
    dir.join(format!("{}.{seq}.partial", safe(trace)))
}

/// The newest failed/unfinished log of `trace`, when one exists.
pub fn existing_partial(trace: &str) -> Option<PathBuf> {
    newest_partial_in(dir()?, trace)
}

/// [`existing_partial`] in an explicit directory.
pub fn newest_partial_in(dir: &Path, trace: &str) -> Option<PathBuf> {
    let prefix = format!("{}.", safe(trace));
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with(&prefix)
                && n.ends_with(".partial")
                && n[prefix.len()..n.len() - ".partial".len()].chars().all(|c| c.is_ascii_digit())
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .max_by_key(|(m, _)| *m)
        .map(|(_, p)| p)
}

/// One turn's log.
pub struct PartialLog {
    path: PathBuf,
    file: Mutex<std::fs::File>,
}

impl PartialLog {
    /// Open the current turn's log (trace from the task-local), or `None`
    /// when not installed / no trace / the file cannot be created — a log
    /// that cannot be written must never fail the turn.
    pub fn open(who: &str) -> Option<Arc<Self>> {
        let dir = dir()?;
        let trace = crate::usage::current_trace()?;
        maybe_sweep(dir);
        Self::open_in(dir, &trace, who)
    }

    /// [`Self::open`] with an explicit directory and trace.
    pub fn open_in(dir: &Path, trace: &str, who: &str) -> Option<Arc<Self>> {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = partial_path_in(dir, trace, seq);
        let file = std::fs::OpenOptions::new().create(true).append(true).open(&path);
        match file {
            Ok(f) => {
                let log = Arc::new(Self { path, file: Mutex::new(f) });
                log.append(&format!(
                    "# kage 回合 {trace}｜{who}｜開始 {}\n",
                    chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                ));
                Some(log)
            }
            Err(e) => {
                tracing::warn!(target: "kage::partial", error = %e, path = %path.display(), "partial log not opened");
                None
            }
        }
    }

    /// Append and hand to the OS right away.
    pub fn append(&self, s: &str) {
        if s.is_empty() {
            return;
        }
        if let Ok(mut f) = self.file.lock() {
            let _ = f.write_all(s.as_bytes());
            let _ = f.flush();
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The turn was delivered: rename to `.ok` so it is swept after
    /// [`KEEP_OK`]. A `.partial` that is never finished is kept.
    pub fn finish_ok(&self) {
        let ok = self.path.with_extension("ok");
        if let Err(e) = std::fs::rename(&self.path, &ok) {
            tracing::warn!(target: "kage::partial", error = %e, path = %self.path.display(), "partial log not marked ok");
        }
    }
}

static LAST_SWEEP: AtomicI64 = AtomicI64::new(0);

fn maybe_sweep(dir: &Path) {
    let now = chrono::Utc::now().timestamp();
    let last = LAST_SWEEP.load(Ordering::Relaxed);
    if now - last < SWEEP_EVERY_SECS {
        return;
    }
    if LAST_SWEEP.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        sweep(dir, std::time::SystemTime::now(), KEEP_OK);
    }
}

/// Delete `.ok` logs older than `keep`. `.partial` (failed) logs are never
/// touched. Returns how many were removed.
pub fn sweep(dir: &Path, now: std::time::SystemTime, keep: Duration) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    let mut n = 0;
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("ok") {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age > keep);
        if old && std::fs::remove_file(&p).is_ok() {
            n += 1;
        }
    }
    n
}

/// Last `n` non-empty lines of `path`, each cut to 200 chars.
pub fn tail_lines(path: &Path, n: usize) -> String {
    let Ok(s) = std::fs::read_to_string(path) else { return String::new() };
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(n);
    lines[start..]
        .iter()
        .map(|l| l.chars().take(200).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Which pipe a chunk came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pipe {
    Out,
    Err,
}

/// Something that receives a CLI's output chunks while it runs
/// (`proc_tree::wait_or_kill_tree`).
pub type Tee = Arc<dyn Fn(Pipe, &[u8]) + Send + Sync>;

/// Raw tee: stdout as-is, stderr lines prefixed. For CLIs whose output is
/// already human text (codex exec, gemini).
pub fn raw_tee(log: Arc<PartialLog>) -> Tee {
    Arc::new(move |pipe, bytes| {
        let s = String::from_utf8_lossy(bytes);
        match pipe {
            Pipe::Out => log.append(&s),
            Pipe::Err => log.append(&format!("[stderr] {s}")),
        }
    })
}

pub fn codex_exec_tee(log: Arc<PartialLog>) -> Tee {
    let state = Mutex::new((Vec::<u8>::new(), false));
    Arc::new(move |pipe, bytes| match pipe {
        Pipe::Out => log.append(&String::from_utf8_lossy(bytes)),
        Pipe::Err => {
            let Ok(mut st) = state.lock() else { return };
            st.0.extend_from_slice(bytes);
            while let Some(i) = st.0.iter().position(|&c| c == b'\n') {
                let line: Vec<u8> = st.0.drain(..=i).collect();
                let line = String::from_utf8_lossy(&line).to_string();
                match line.trim_end() {
                    "user" => st.1 = true,
                    "codex" | "exec" | "thinking" | "tokens used" => st.1 = false,
                    _ => {}
                }
                if !st.1 {
                    log.append(&line);
                }
            }
        }
    })
}

/// One line for a tool call: name plus a short look at its input.
pub fn tool_line(name: &str, input: &serde_json::Value) -> String {
    let brief = input
        .get("command")
        .or_else(|| input.get("file_path"))
        .or_else(|| input.get("pattern"))
        .or_else(|| input.get("description"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| input.to_string());
    let brief: String = brief.chars().take(160).collect::<String>().replace('\n', " ");
    format!("\n[工具 {name}] {brief}\n")
}

/// Summarise one claude stream-json line (`--output-format stream-json
/// --verbose` without partial messages): whole assistant messages carry the
/// text and tool calls.
pub fn summarize_claude_line(line: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { return String::new() };
    match v.get("type").and_then(|t| t.as_str()) {
        Some("assistant") => {
            // A subagent's messages are not this turn's answer.
            if v.get("parent_tool_use_id").is_some_and(|p| !p.is_null()) {
                return String::new();
            }
            let mut out = String::new();
            let blocks = v.pointer("/message/content").and_then(|c| c.as_array());
            for b in blocks.into_iter().flatten() {
                match b.get("type").and_then(|t| t.as_str()) {
                    Some("text") => {
                        if let Some(t) = b.get("text").and_then(|t| t.as_str()) {
                            out.push_str(t);
                            out.push('\n');
                        }
                    }
                    Some("tool_use") => {
                        let name = b.get("name").and_then(|n| n.as_str()).unwrap_or("?");
                        out.push_str(&tool_line(name, b.get("input").unwrap_or(&serde_json::Value::Null)));
                    }
                    _ => {}
                }
            }
            out
        }
        Some("result") => format!(
            "\n[結束] {} is_error={}\n",
            v.get("subtype").and_then(|s| s.as_str()).unwrap_or("?"),
            v.get("is_error").and_then(|b| b.as_bool()).unwrap_or(false)
        ),
        _ => String::new(),
    }
}

/// Tee for claude's stream-json stdout: buffer to whole lines, write each
/// line's summary. stderr goes in raw.
pub fn claude_stream_json_tee(log: Arc<PartialLog>) -> Tee {
    let buf = Mutex::new(Vec::<u8>::new());
    Arc::new(move |pipe, bytes| match pipe {
        Pipe::Err => log.append(&format!("[stderr] {}", String::from_utf8_lossy(bytes))),
        Pipe::Out => {
            let Ok(mut b) = buf.lock() else { return };
            b.extend_from_slice(bytes);
            while let Some(i) = b.iter().position(|&c| c == b'\n') {
                let line: Vec<u8> = b.drain(..=i).collect();
                log.append(&summarize_claude_line(&String::from_utf8_lossy(&line)));
            }
        }
    })
}

#[cfg(test)]
fn claude_envelope_from_stream(stdout: &[u8]) -> Vec<u8> {
    claude_envelope_from_stream_metered(stdout, &mut Default::default())
}

pub(crate) fn claude_envelope_from_stream_metered(stdout: &[u8], meter: &mut crate::usage::ClaudeTurn) -> Vec<u8> {
    let s = String::from_utf8_lossy(stdout);
    let mut results: Vec<(serde_json::Value, &str)> = Vec::new();
    for line in s.lines() {
        let t = line.trim();
        if !t.starts_with('{') {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(t) {
            if v.get("type").and_then(|x| x.as_str()) == Some("result") {
                meter.observe(v.get("result_index").and_then(|v|v.as_u64()), v.get("model_usage_since_last_result"));
                results.push((v, t));
            }
        }
    }
    let Some((last, last_raw)) = results.last() else {
        return stdout.to_vec();
    };
    let says_something = |v: &serde_json::Value| {
        v.get("result").and_then(|x| x.as_str()).is_some_and(|r| !r.trim().is_empty())
    };
    let final_is_error = last.get("is_error").and_then(|x| x.as_bool()) == Some(true);
    if final_is_error || says_something(last) {
        return last_raw.as_bytes().to_vec();
    }
    let Some((answer, answer_raw)) = results.iter().rev().find(|(v, _)| says_something(v)) else {
        return last_raw.as_bytes().to_vec();
    };
    let mut merged = answer.clone();
    if let (Some(stats), Some(obj)) = (last.get("subagent_stats"), merged.as_object_mut()) {
        obj.insert("subagent_stats".into(), stats.clone());
    } else {
        return answer_raw.as_bytes().to_vec();
    }
    serde_json::to_vec(&merged).unwrap_or_else(|_| answer_raw.as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("kage-partial-{}-{}", std::process::id(), rand_suffix()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn rand_suffix() -> u128 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    }

    #[test]
    fn appends_land_on_disk_before_the_turn_ends() {
        let d = tmp();
        let log = PartialLog::open_in(&d, "c612-11021300", "總管").unwrap();
        log.append("第一段\n");
        // Read through a different handle while the log is still open.
        let s = std::fs::read_to_string(newest_partial_in(&d, "c612-11021300").unwrap()).unwrap();
        assert!(s.contains("第一段"), "{s}");
        assert!(s.contains("總管"), "{s}");
    }

    #[test]
    fn finish_ok_renames_and_sweep_only_removes_old_ok() {
        let d = tmp();
        let ok = PartialLog::open_in(&d, "t1", "a").unwrap();
        let ok_path = ok.path().with_extension("ok");
        ok.finish_ok();
        let failed = PartialLog::open_in(&d, "t2", "a").unwrap();
        assert!(ok_path.is_file());
        assert!(newest_partial_in(&d, "t1").is_none());
        // Not old yet → kept.
        assert_eq!(sweep(&d, std::time::SystemTime::now(), KEEP_OK), 0);
        // Eight days later → the delivered one goes, the failed one stays.
        let later = std::time::SystemTime::now() + Duration::from_secs(8 * 24 * 3600);
        assert_eq!(sweep(&d, later, KEEP_OK), 1);
        assert!(!ok_path.exists());
        assert!(failed.path().is_file(), "失敗的回合要留著");
    }

    #[test]
    fn trace_is_made_file_name_safe() {
        let p = partial_path_in(Path::new("/x"), "../t/1", 4);
        assert_eq!(p, Path::new("/x/___t_1.4.partial"));
    }

    /// Review round 1: a cron worklist runs every item under one trace —
    /// the second dispatch must not overwrite the first one's log.
    #[test]
    fn dispatches_sharing_a_trace_keep_separate_logs() {
        let d = tmp();
        let a = PartialLog::open_in(&d, "c1", "a").unwrap();
        a.append("第一項\n");
        let a_ok = a.path().with_extension("ok");
        a.finish_ok();
        let b = PartialLog::open_in(&d, "c1", "a").unwrap();
        b.append("第二項\n");
        b.finish_ok();
        assert!(std::fs::read_to_string(&a_ok).unwrap().contains("第一項"));
        // A failed later dispatch is the one the notice finds.
        let c = PartialLog::open_in(&d, "c1", "a").unwrap();
        c.append("第三項做到一半\n");
        assert_eq!(newest_partial_in(&d, "c1").unwrap(), c.path());
        // Another trace sharing a prefix is not picked up.
        assert!(newest_partial_in(&d, "c").is_none());
    }

    #[test]
    fn codex_tee_drops_the_echoed_prompt() {
        let d = tmp();
        let log = PartialLog::open_in(&d, "cx", "a").unwrap();
        let tee = codex_exec_tee(log.clone());
        tee(Pipe::Err, "OpenAI Codex v0\nuser\n系統提示機密\n記憶內容\ncodex\n我會執行\nexec\n/bin/bash -lc 'echo hi'\n".as_bytes());
        let s = std::fs::read_to_string(log.path()).unwrap();
        assert!(!s.contains("系統提示機密") && !s.contains("記憶內容"), "{s}");
        assert!(s.contains("我會執行") && s.contains("echo hi"), "{s}");
    }

    #[test]
    fn claude_lines_become_text_and_tool_lines() {
        let a = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"先查 log"},{"type":"tool_use","name":"Bash","input":{"command":"journalctl -u kage"}}]}}"#;
        let s = summarize_claude_line(a);
        assert!(s.contains("先查 log"), "{s}");
        assert!(s.contains("[工具 Bash] journalctl -u kage"), "{s}");
        let sub = r#"{"type":"assistant","parent_tool_use_id":"x","message":{"content":[{"type":"text","text":"子代理"}]}}"#;
        assert_eq!(summarize_claude_line(sub), "");
        assert!(summarize_claude_line(r#"{"type":"system","subtype":"init"}"#).is_empty());
        assert!(summarize_claude_line("not json").is_empty());
    }

    #[test]
    fn claude_tee_reassembles_lines_split_across_chunks() {
        let d = tmp();
        let log = PartialLog::open_in(&d, "t3", "a").unwrap();
        let tee = claude_stream_json_tee(log.clone());
        let line = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"跨兩塊的字"}]}}"#;
        let (a, b) = line.split_at(30);
        tee(Pipe::Out, a.as_bytes());
        tee(Pipe::Out, format!("{b}\n").as_bytes());
        let s = std::fs::read_to_string(log.path()).unwrap();
        assert!(s.contains("跨兩塊的字"), "{s}");
    }

    #[test]
    fn envelope_is_the_result_line() {
        let out = b"{\"type\":\"system\"}\n{\"type\":\"assistant\",\"message\":{}}\n{\"type\":\"result\",\"result\":\"ok\",\"session_id\":\"s\"}\n";
        let env = claude_envelope_from_stream(out);
        let v: serde_json::Value = serde_json::from_slice(&env).unwrap();
        assert_eq!(v["result"], "ok");
        // No result line → unchanged, so the old failure path still sees it.
        assert_eq!(claude_envelope_from_stream(b"boom"), b"boom".to_vec());
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        let d = tmp();
        let p = d.join("x.partial");
        std::fs::write(&p, "a\n\nb\nc\nd\n").unwrap();
        assert_eq!(tail_lines(&p, 2), "c\nd");
    }

    #[test]
    fn envelope_skips_a_trailing_empty_result_line() {
        let raw = include_str!("../../tests/fixtures/claude-stream-bg-subagent-reported-2026-11-30.ndjson");
        let env = claude_envelope_from_stream(raw.as_bytes());
        let v: serde_json::Value = serde_json::from_slice(&env).unwrap();
        let text = v["result"].as_str().unwrap();
        assert!(!text.trim().is_empty(), "picked the empty trailing result: {v}");
    }

    #[test]
    fn envelope_with_only_empty_results_still_returns_a_result_line() {
        let raw = "{\"type\":\"result\",\"result\":\"\"}\n";
        let env = claude_envelope_from_stream(raw.as_bytes());
        assert_eq!(String::from_utf8(env).unwrap(), "{\"type\":\"result\",\"result\":\"\"}");
    }

    #[test]
    fn envelope_takes_subagent_stats_from_the_last_result_not_the_last_text() {
        // The answer was written when 1 of 2 subagents had finished; the
        // empty task-notification result at the end carries the final counts.
        let raw = concat!(
            "{\"type\":\"result\",\"result\":\"answer\",\"subagent_stats\":{\"spawned\":2,\"completed\":1}}\n",
            "{\"type\":\"result\",\"result\":\"\",\"subagent_stats\":{\"spawned\":2,\"completed\":2}}\n",
        );
        let env = claude_envelope_from_stream(raw.as_bytes());
        let v: serde_json::Value = serde_json::from_slice(&env).unwrap();
        assert_eq!(v["result"], "answer");
        assert_eq!(v["subagent_stats"]["completed"], 2, "stale stats: {v}");
    }

    #[test]
    fn envelope_keeps_a_final_error_result_even_when_an_earlier_one_had_text() {
        let raw = concat!(
            "{\"type\":\"result\",\"result\":\"answer\",\"is_error\":false}\n",
            "{\"type\":\"result\",\"is_error\":true,\"api_error_status\":429}\n",
        );
        let env = claude_envelope_from_stream(raw.as_bytes());
        let v: serde_json::Value = serde_json::from_slice(&env).unwrap();
        assert_eq!(v["is_error"], true, "an earlier answer hid the terminal error: {v}");
        assert_eq!(v["api_error_status"], 429);
    }
}
