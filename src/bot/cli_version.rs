//! Which version of each vendor's CLI a turn ran on — and what to do when the
//! first turn on a new one fails.
//!
//! The CLIs update themselves (`claude` in the background, `codex` through its
//! package manager) and the update button runs the same updaters. A version
//! that turns out to be broken used to show up only as turns failing, with
//! nothing saying "this started when the version changed". Before every turn
//! kage now reads the installed version of the program the dispatcher is about
//! to start ([`CliRun`]; [`Vendor::version_source`] says how it is read);
//! when it differs from the last one it saw, it writes the change to
//! `<data>/cli-versions.jsonl`. Gemini's version is not tracked (see its
//! entry in the contract). If the first turn that runs on the new version and
//! gives a verdict fails for a reason that blames the binary,
//! [`Vendor::rollback_plan`] decides what happens next: the Claude link is
//! pointed back at the previous version's folder (only while that folder is
//! still there, and only once per version — an updater that installs the
//! version again is not fought); codex is only reported. Either way the owner
//! is told, once.
//!
//! What counts as "the binary's fault" is [`failure_blames_the_binary`]: a
//! usage limit, an overloaded vendor, a timeout or a cancel says nothing
//! about the version, so such a turn gives no verdict and the version stays
//! on trial. A login that expired looks like a backend failure and will be
//! taken for one — the rollback it causes is harmless (same login, older
//! binary) and happens once.
//!
//! Wiring: [`crate::bot::DispatcherRouter`] begins and finishes a ticket
//! around every dispatch (`guarded` there; the router tests assert it on the
//! four dispatch methods).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::bot::dispatcher::{CliRun, DispatchError};
use crate::bot::vendor::{RollbackPlan, Vendor, VersionSource};

/// One line per version change, rollback and first sighting.
pub const LOG_FILE: &str = "cli-versions.jsonl";
const STATE_FILE: &str = "cli-version-state.json";
/// A version read by running the CLI is reused this long — as long as the
/// executable it was asked of is still the same file: one process per turn
/// would cost more than the answer is worth.
const COMMAND_CACHE: Duration = Duration::from_secs(300);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

/// What kage remembers about one vendor's CLI between turns.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct VendorState {
    /// The version the last turn ran on.
    current: String,
    /// The version before that, while it may still be rolled back to.
    previous: Option<String>,
    /// `current` has not yet had a turn that gave a verdict.
    first_turn_pending: bool,
    /// Versions kage already went back from; it does not go back twice.
    rolled_back_from: Vec<String>,
}

type Notifier = Arc<dyn Fn(String) + Send + Sync>;
type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Which file a program resolved to, and what state it was in: a cached
/// version is only the answer of the executable it was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExeIdentity {
    canonical: PathBuf,
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
}

impl ExeIdentity {
    /// One `stat` (following links); no process is started.
    fn of(exe: &Path) -> Option<Self> {
        let canonical = std::fs::canonicalize(exe).ok()?;
        let meta = std::fs::metadata(&canonical).ok()?;
        Some(Self { canonical, dev: meta.dev(), ino: meta.ino(), size: meta.size(), mtime: (meta.mtime(), meta.mtime_nsec()) })
    }
}

/// A version read by running a command, and what it was read from.
struct CachedVersion {
    at: Instant,
    exe: Option<ExeIdentity>,
    value: Option<String>,
}

/// The version tracker. One per kage, shared by the router.
pub struct CliVersions {
    data_dir: PathBuf,
    home: PathBuf,
    cache_ttl: Duration,
    /// How long a version command may run before it is killed.
    command_timeout: Duration,
    cache: Mutex<HashMap<Vendor, CachedVersion>>,
    /// One probe at a time per vendor: turns that arrive together after the
    /// cache expired wait for the first one's answer instead of each running
    /// the command.
    probes: Mutex<HashMap<Vendor, Arc<tokio::sync::Mutex<()>>>>,
    /// Environment lookup (`PATH`); replaceable in tests.
    env: EnvLookup,
    /// What the update button's updater did: the version it left installed,
    /// and who to credit. Only used for a change to exactly that version.
    how: Mutex<HashMap<Vendor, (String, &'static str)>>,
    /// The run a vendor's last turn began with, for reading its version again.
    last_run: Mutex<HashMap<Vendor, CliRun>>,
    /// Vendors whose CLI is not tracked (and said so once).
    untracked_said: Mutex<HashSet<Vendor>>,
    /// How many tickets were settled — lets a test wait for a verdict that is
    /// decided off the turn's path.
    settled: AtomicU64,
    /// Serialises read-modify-write of the state file.
    io: Mutex<()>,
    notifier: Mutex<Option<Notifier>>,
    /// Notices raised before a notifier existed (boot).
    queued: Mutex<Vec<String>>,
}

/// What [`CliVersions::begin`] found, handed back to [`CliVersions::finish`].
#[derive(Debug, Clone)]
pub struct Ticket {
    vendor: Vendor,
    /// `None` when the version could not be read: nothing is tracked.
    version: Option<String>,
    /// This turn is on a version that has not had a verdict yet.
    first: bool,
}

impl Ticket {
    /// Whether this turn is the one that decides about a new version.
    pub fn is_first_on_new_version(&self) -> bool {
        self.first
    }
}

static GLOBAL: OnceLock<Arc<CliVersions>> = OnceLock::new();

/// Create the tracker for this kage (once) and return it.
pub fn install(data_dir: &Path) -> Arc<CliVersions> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    GLOBAL
        .get_or_init(|| Arc::new(CliVersions::new(data_dir.to_path_buf(), home)))
        .clone()
}

/// The update button ran `vendor`'s updater and it exited 0: if that changed
/// the installed version, a change seen next is recorded as made by it.
pub async fn note_updater_ran(vendor: Vendor) {
    if let Some(versions) = GLOBAL.get() {
        versions.note_updater_ran_on(vendor).await;
    }
}

/// Whether the process `pid`, started as `program`, runs the executable that
/// is installed now: `Some(false)` when that file has been replaced or removed
/// under it, `None` when it cannot be told.
///
/// A launcher that cannot replace itself with the real program (npm's `node`
/// shim on a Node without `process.execve`) keeps its own executable and runs
/// the program as a child, so a direct child carrying `program`'s file name
/// counts as the process too.
pub fn process_runs_installed(pid: u32, program: &Path) -> Option<bool> {
    let text = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    if exe_link_says_replaced(&text.to_string_lossy()) {
        return Some(false);
    }
    let Some(name) = program.file_name() else {
        return Some(true);
    };
    let children: Vec<String> = child_pids(pid)
        .into_iter()
        .filter_map(|c| std::fs::read_link(format!("/proc/{c}/exe")).ok())
        .map(|l| l.to_string_lossy().into_owned())
        .collect();
    Some(!replaced_namesake(&children, &name.to_string_lossy()))
}

/// Direct children of `pid`, across all of its threads.
fn child_pids(pid: u32) -> Vec<u32> {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    tasks
        .flatten()
        .filter_map(|t| std::fs::read_to_string(t.path().join("children")).ok())
        .flat_map(|list| {
            list.split_whitespace()
                .filter_map(|c| c.parse().ok())
                .collect::<Vec<u32>>()
        })
        .collect()
}

/// Whether one of the `/proc/<pid>/exe` texts in `links` is a replaced
/// executable whose file name is `name`.
fn replaced_namesake(links: &[String], name: &str) -> bool {
    links.iter().any(|l| {
        exe_link_says_replaced(l)
            && Path::new(l.trim_end_matches(" (deleted)"))
                .file_name()
                .is_some_and(|f| f.to_string_lossy() == name)
    })
}

/// `/proc/<pid>/exe` names a file that no longer exists as `<path> (deleted)`.
fn exe_link_says_replaced(link_text: &str) -> bool {
    link_text.ends_with(" (deleted)")
}

impl CliVersions {
    /// A tracker keeping its files in `data_dir`, reading links under `home`.
    pub fn new(data_dir: PathBuf, home: PathBuf) -> Self {
        Self {
            data_dir,
            home,
            cache_ttl: COMMAND_CACHE,
            command_timeout: COMMAND_TIMEOUT,
            cache: Mutex::new(HashMap::new()),
            probes: Mutex::new(HashMap::new()),
            // Tests start with none, so the machine they run on cannot steer them.
            env: if cfg!(test) {
                Arc::new(|_| None)
            } else {
                Arc::new(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
            },
            how: Mutex::new(HashMap::new()),
            last_run: Mutex::new(HashMap::new()),
            untracked_said: Mutex::new(HashSet::new()),
            settled: AtomicU64::new(0),
            io: Mutex::new(()),
            notifier: Mutex::new(None),
            queued: Mutex::new(Vec::new()),
        }
    }

    /// Read environment variables (`PATH`) through `env` instead of the process's. For tests.
    pub fn with_env(mut self, env: EnvLookup) -> Self {
        self.env = env;
        self
    }

    /// Keep a command's version for `ttl` instead of the default. For tests.
    pub fn with_cache_ttl(mut self, ttl: Duration) -> Self {
        self.cache_ttl = ttl;
        self
    }

    /// Kill a version command that runs longer than `timeout`. For tests.
    pub fn with_command_timeout(mut self, timeout: Duration) -> Self {
        self.command_timeout = timeout;
        self
    }

    /// How many tickets have been settled by [`Self::finish`] so far.
    pub fn settled_count(&self) -> u64 {
        self.settled.load(Ordering::SeqCst)
    }

    /// Where notices go (the owner's topic). Anything raised before this was
    /// set is sent now.
    pub fn set_notifier(&self, notifier: Notifier) {
        let queued: Vec<String> = std::mem::take(&mut *self.queued.lock().unwrap());
        for text in queued {
            notifier(text);
        }
        *self.notifier.lock().unwrap() = Some(notifier);
    }

    fn notify(&self, text: String) {
        match self.notifier.lock().unwrap().as_ref() {
            Some(send) => send(text),
            None => self.queued.lock().unwrap().push(text),
        }
    }

    /// The program a run names, as `Command::new` would find it: a name with
    /// a slash is itself, a bare name is the first executable file on `PATH`.
    fn resolve_program(&self, program: &Path) -> Option<PathBuf> {
        if program.components().count() != 1 || program.is_absolute() {
            return Some(program.to_path_buf());
        }
        let path = (self.env)("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join(program))
            .find(|candidate| is_executable_file(candidate))
    }

    /// The installed version of the CLI `run` starts, when it can be read —
    /// of the very program the dispatcher runs.
    pub async fn installed_version(&self, run: &CliRun) -> Option<String> {
        self.read_version(run, false).await
    }

    async fn read_version(&self, run: &CliRun, fresh: bool) -> Option<String> {
        let vendor = run.vendor;
        match vendor.version_source() {
            VersionSource::LinkedVersionDir { link } => {
                let tracked = self.home.join(link);
                // Only the link itself counts: the dispatcher may start some
                // other executable that is first on `PATH`, and what this
                // link names says nothing about that one.
                if self.resolve_program(&run.program).as_deref() != Some(tracked.as_path()) {
                    self.say_untracked(vendor, &run.program);
                    return None;
                }
                linked_version(&tracked)
            }
            VersionSource::Command { args } => {
                let Some(exe) = self.resolve_program(&run.program) else {
                    self.say_untracked(vendor, &run.program);
                    return None;
                };
                let gate = self.probes.lock().unwrap().entry(vendor).or_default().clone();
                let _one_at_a_time = gate.lock().await;
                // Same file, same state: nothing to ask again.
                let identity = ExeIdentity::of(&exe);
                if !fresh {
                    if let Some(cached) = self.cache.lock().unwrap().get(&vendor) {
                        if cached.at.elapsed() < self.cache_ttl && identity.is_some() && cached.exe == identity {
                            return cached.value.clone();
                        }
                    }
                }
                let argv = args.iter().map(|a| a.to_string()).collect();
                let value = command_version(exe, argv, self.command_timeout).await;
                self.cache
                    .lock()
                    .unwrap()
                    .insert(vendor, CachedVersion { at: Instant::now(), exe: identity, value: value.clone() });
                value
            }
            VersionSource::NotApplicable(_) => None,
        }
    }

    fn say_untracked(&self, vendor: Vendor, program: &Path) {
        if self.untracked_said.lock().unwrap().insert(vendor) {
            info!(target: "kage::cli_version", vendor = vendor.key(), program = %program.display(), "the CLI version is not tracked: the dispatcher's program is not the one that can be read");
        }
    }

    /// The update button's updater exited 0: read the version again, from the
    /// program the last turn used and not from the cache, and keep the mark
    /// only when that differs from what is on record — an updater that found
    /// nothing new changed nothing.
    pub async fn note_updater_ran_on(&self, vendor: Vendor) {
        let Some(run) = self.last_run.lock().unwrap().get(&vendor).cloned() else { return };
        let Some(now) = self.read_version(&run, true).await else { return };
        let current = {
            let _io = self.io.lock().unwrap();
            self.load().get(vendor.key()).map(|e| e.current.clone()).unwrap_or_default()
        };
        if !current.is_empty() && now != current {
            self.how.lock().unwrap().insert(vendor, (now, "update-button"));
        }
    }

    /// Before a turn on `vendor`'s CLI: read the version, write down a change.
    pub async fn begin(&self, run: &CliRun) -> Ticket {
        let vendor = run.vendor;
        self.last_run.lock().unwrap().insert(vendor, run.clone());
        let Some(version) = self.installed_version(run).await else {
            return Ticket { vendor, version: None, first: false };
        };
        let _io = self.io.lock().unwrap();
        let mut state = self.load();
        let key = vendor.key().to_string();
        let entry = state.entry(key).or_default();
        if entry.current.is_empty() {
            // First sighting: a baseline, not a change.
            entry.current = version.clone();
            self.append_log(serde_json::json!({
                "ts": chrono::Utc::now().to_rfc3339(),
                "vendor": vendor.key(),
                "event": "first_seen",
                "version": version,
            }));
            self.save(&state);
            return Ticket { vendor, version: Some(version), first: false };
        }
        if entry.current != version {
            // Only a change uses up the cause the update button left: a turn
            // that sees nothing new leaves it for the one that does. A mark
            // for some other version than this one is not this change's.
            let how = match self.how.lock().unwrap().remove(&vendor) {
                Some((marked, how)) if marked == version => how,
                _ => "observed",
            };
            let from = std::mem::replace(&mut entry.current, version.clone());
            entry.previous = Some(from.clone());
            entry.first_turn_pending = true;
            info!(target: "kage::cli_version", vendor = vendor.key(), %from, to = %version, how, "CLI version changed");
            self.append_log(serde_json::json!({
                "ts": chrono::Utc::now().to_rfc3339(),
                "vendor": vendor.key(),
                "event": "change",
                "from": from,
                "to": version,
                "how": how,
            }));
        }
        // Only a turn that runs on the installed version can judge it; one on
        // a process that predates the install (or whose state is not known)
        // cannot.
        let first = entry.first_turn_pending && run.runs_installed == Some(true);
        self.save(&state);
        Ticket { vendor, version: Some(version), first }
    }

    /// After the turn: the first one to give a verdict on a new version
    /// either clears it or, when it failed because of the binary, sends it
    /// back (or just reports it).
    pub fn finish(&self, ticket: &Ticket, outcome: Result<(), &DispatchError>) {
        let _settled = SettledOnExit(&self.settled);
        let Some(version) = &ticket.version else { return };
        if !ticket.first {
            return;
        }
        let vendor = ticket.vendor;
        let _io = self.io.lock().unwrap();
        let mut state = self.load();
        let Some(entry) = state.get_mut(vendor.key()) else { return };
        // Another turn already decided, or the version moved on meanwhile.
        if !entry.first_turn_pending || &entry.current != version {
            return;
        }
        let error = match outcome {
            Ok(()) => {
                entry.first_turn_pending = false;
                self.save(&state);
                return;
            }
            Err(e) if !failure_blames_the_binary(e) => return,
            Err(e) => e,
        };
        entry.first_turn_pending = false;
        let bad = entry.current.clone();
        let short = short_error(error);
        let outcome_text = match vendor.rollback_plan() {
            RollbackPlan::RelinkPreviousVersion { link } => {
                if entry.rolled_back_from.contains(&bad) {
                    format!("這一版之前已經退回過一次，這次不再自動退（避免和更新器來回切），維持 {bad}。")
                } else if let Some(now) = linked_version(&self.home.join(link)).filter(|now| *now != bad) {
                    // An updater moved the link on while the turn ran: what
                    // it points at now is not the version that failed.
                    format!("連結已經指到 {now}（不是失敗的 {bad}），不動它。")
                } else if let Some(previous) = entry.previous.clone() {
                    match relink_previous(&self.home.join(link), &previous) {
                        Ok(()) => {
                            entry.rolled_back_from.push(bad.clone());
                            entry.current = previous.clone();
                            entry.previous = None;
                            self.append_log(serde_json::json!({
                                "ts": chrono::Utc::now().to_rfc3339(),
                                "vendor": vendor.key(),
                                "event": "rollback",
                                "from": bad,
                                "to": previous,
                                "reason": short,
                            }));
                            format!("已自動退回 {previous}。")
                        }
                        Err(why) => format!("沒有退回：{why}。維持 {bad}。"),
                    }
                } else {
                    format!("沒有上一版的紀錄可退，維持 {bad}。")
                }
            }
            RollbackPlan::NotApplicable(why) => format!("不會自動退版（{why}），維持 {bad}。"),
        };
        self.save(&state);
        warn!(target: "kage::cli_version", vendor = vendor.key(), version = %bad, error = %short, "first turn on a new CLI version failed");
        self.notify(format!(
            "{} CLI 換版後的第一個回合就失敗了（版本 {bad}）：{short}\n{outcome_text}",
            vendor.key()
        ));
    }

    fn load(&self) -> BTreeMap<String, VendorState> {
        std::fs::read_to_string(self.data_dir.join(STATE_FILE))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save(&self, state: &BTreeMap<String, VendorState>) {
        let path = self.data_dir.join(STATE_FILE);
        let tmp = self.data_dir.join(format!("{STATE_FILE}.tmp"));
        let res = std::fs::create_dir_all(&self.data_dir)
            .and_then(|()| std::fs::write(&tmp, serde_json::to_string(state).unwrap_or_default()))
            .and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(e) = res {
            warn!(target: "kage::cli_version", "state write failed: {e}");
        }
    }

    fn append_log(&self, line: serde_json::Value) {
        use std::io::Write;
        let res = std::fs::create_dir_all(&self.data_dir).and_then(|()| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.data_dir.join(LOG_FILE))
                .and_then(|mut f| writeln!(f, "{line}"))
        });
        if let Err(e) = res {
            warn!(target: "kage::cli_version", "version log write failed: {e}");
        }
    }
}

/// Counts a settled ticket on every way out of [`CliVersions::finish`].
struct SettledOnExit<'a>(&'a AtomicU64);

impl Drop for SettledOnExit<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Whether a failed turn says the CLI binary is at fault.
///
/// Exhaustive on purpose: a new [`DispatchError`] has to say which side it is
/// on. Only a failure of the process itself counts; limits, a busy vendor, a
/// timeout and a cancel say nothing about the version.
pub fn failure_blames_the_binary(error: &DispatchError) -> bool {
    match error {
        // A stale session the dispatcher already cleared, or a model the
        // vendor does not know, is the request's fault, not the binary's.
        DispatchError::Backend { message, .. } => !is_a_request_problem(message),
        DispatchError::NoOutput { .. } => true,
        DispatchError::Timeout(_)
        | DispatchError::Cancelled(_)
        | DispatchError::StopUnconfirmed { .. }
        | DispatchError::UpstreamBusy { .. }
        | DispatchError::RateLimited { .. } => false,
    }
}

/// Backend messages that name the session or the model, not the process.
fn is_a_request_problem(message: &str) -> bool {
    let m = message.to_lowercase();
    m.starts_with(&crate::bot::claude_cli_dispatcher::STALE_RESUME_MSG_PREFIX.to_lowercase())
        || crate::bot::claude_cli_dispatcher::detect_stale_resume(message)
        || ["model_not_found", "model not found", "invalid model", "unknown model", "does not exist"]
            .iter()
            .any(|needle| m.contains(needle))
}

fn short_error(error: &DispatchError) -> String {
    let text = error.to_string();
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() > 200 {
        format!("{}…", line.chars().take(200).collect::<String>())
    } else {
        line.to_string()
    }
}

/// The version a link names: the last component of what it points at.
fn linked_version(link: &Path) -> Option<String> {
    let target = std::fs::read_link(link).ok()?;
    let name = target.file_name()?.to_string_lossy().to_string();
    name.starts_with(|c: char| c.is_ascii_digit()).then_some(name)
}

/// Point `link` at the sibling of its current target named `previous`, if
/// that is still there. The swap is one rename, so no turn ever sees a
/// missing link.
fn relink_previous(link: &Path, previous: &str) -> Result<(), String> {
    let target = std::fs::read_link(link).map_err(|e| format!("讀不到連結 {}：{e}", link.display()))?;
    let target = if target.is_absolute() {
        target
    } else {
        link.parent().unwrap_or_else(|| Path::new("/")).join(target)
    };
    let folder = target.parent().ok_or_else(|| "連結指向的位置沒有上層資料夾".to_string())?;
    let old = folder.join(previous);
    if old.symlink_metadata().is_err() {
        return Err(format!("上一版 {previous} 已經不在了"));
    }
    let name = link.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let tmp = link.with_file_name(format!(".{name}.kage-rollback"));
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(&old, &tmp)
        .and_then(|()| std::fs::rename(&tmp, link))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("改連結失敗：{e}")
        })
}

/// Run `exe args…` and take the version from the first line of its output.
/// A command that is still running at `timeout` is killed together with
/// everything it started, and reaped.
async fn command_version(exe: PathBuf, args: Vec<String>, timeout: Duration) -> Option<String> {
    // std::process in a blocking thread, as the nightly probe does: a shared
    // SIGCHLD driver can leave a short-lived child unreaped under load. The
    // thread keeps the deadline itself, so a hung CLI cannot outlive it.
    tokio::task::spawn_blocking(move || run_with_deadline(&exe, &args, timeout))
        .await
        .ok()
        .flatten()
        .and_then(|out| parse_version_line(&out))
}

/// The stdout of `exe args…` when it exits 0 before `timeout`.
fn run_with_deadline(exe: &Path, args: &[String], timeout: Duration) -> Option<String> {
    use std::io::Read;
    let mut child = std::process::Command::new(exe)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        // Its own process group: the whole tree can be killed at once.
        .process_group(0)
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                kill_group(child.id());
                let _ = child.wait();
                return None;
            }
        }
    };
    if !status.success() {
        return None;
    }
    // The output is read after the exit: a version line is tiny.
    let mut out = Vec::new();
    child.stdout.take()?.take(64 * 1024).read_to_end(&mut out).ok()?;
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// SIGKILL the process group `pgid` (the child's, set by `process_group(0)`).
fn kill_group(pgid: u32) {
    // SAFETY: killpg only sends a signal.
    unsafe {
        libc::killpg(pgid as libc::pid_t, libc::SIGKILL);
    }
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

/// `codex-cli 0.172.0` → `0.172.0`; a bare `0.53.1` stays. The version is
/// the last word of the first line that starts with a digit.
pub fn parse_version_line(output: &str) -> Option<String> {
    let first = output.lines().find(|l| !l.trim().is_empty())?;
    first
        .split_whitespace()
        .rev()
        .find(|w| w.starts_with(|c: char| c.is_ascii_digit()))
        .map(|w| w.trim_end_matches(|c: char| !c.is_ascii_alphanumeric()).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    /// A home with Claude's versions folder and its link on `current`.
    fn claude_home(versions: &[&str], current: &str) -> tempfile::TempDir {
        let home = tempdir().unwrap();
        let dir = home.path().join(".local/share/claude/versions");
        std::fs::create_dir_all(&dir).unwrap();
        for v in versions {
            std::fs::write(dir.join(v), "binary").unwrap();
        }
        std::fs::create_dir_all(home.path().join(".local/bin")).unwrap();
        symlink(dir.join(current), home.path().join(".local/bin/claude")).unwrap();
        home
    }

    /// The run of the Claude dispatcher whose program is the link itself.
    fn claude_run(home: &Path) -> CliRun {
        CliRun { vendor: Vendor::Claude, program: home.join(".local/bin/claude"), runs_installed: Some(true) }
    }

    fn codex_run(program: PathBuf, runs_installed: Option<bool>) -> CliRun {
        CliRun { vendor: Vendor::Codex, program, runs_installed }
    }

    fn point_claude_at(home: &Path, version: &str) {
        let link = home.join(".local/bin/claude");
        std::fs::remove_file(&link).unwrap();
        symlink(home.join(".local/share/claude/versions").join(version), link).unwrap();
    }

    fn claude_now(home: &Path) -> String {
        linked_version(&home.join(".local/bin/claude")).unwrap()
    }

    fn tracker(home: &Path) -> (CliVersions, tempfile::TempDir, Arc<Mutex<Vec<String>>>) {
        let data = tempdir().unwrap();
        let t = CliVersions::new(data.path().to_path_buf(), home.to_path_buf());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        t.set_notifier(Arc::new(move |text| sink.lock().unwrap().push(text)));
        (t, data, seen)
    }

    fn broken() -> DispatchError {
        DispatchError::Backend { agent: "a".into(), message: "process exited 1".into() }
    }

    fn quota() -> DispatchError {
        DispatchError::RateLimited { agent: "a".into(), vendor: "claude".into(), retry_at: None, raw: String::new() }
    }

    fn log_lines(data: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(data.join(LOG_FILE))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn a_version_change_is_written_down_once() {
        let home = claude_home(&["2.1.331", "2.1.332"], "2.1.331");
        let (t, data, _) = tracker(home.path());

        let first = t.begin(&claude_run(home.path())).await;
        assert!(!first.is_first_on_new_version(), "the first sighting is a baseline");
        t.begin(&claude_run(home.path())).await;
        point_claude_at(home.path(), "2.1.332");
        let after = t.begin(&claude_run(home.path())).await;
        t.begin(&claude_run(home.path())).await;

        assert!(after.is_first_on_new_version());
        let lines = log_lines(data.path());
        let events: Vec<&str> = lines.iter().map(|l| l["event"].as_str().unwrap()).collect();
        assert_eq!(events, ["first_seen", "change"], "{lines:?}");
        assert_eq!(lines[1]["from"], "2.1.331");
        assert_eq!(lines[1]["to"], "2.1.332");
        assert_eq!(lines[1]["vendor"], "claude");
        assert_eq!(lines[1]["how"], "observed");
        assert!(lines[1]["ts"].as_str().is_some_and(|t| t.contains('T')));
    }

    #[tokio::test]
    async fn the_first_turn_failing_on_a_new_version_goes_back_and_tells_the_owner() {
        let home = claude_home(&["2.1.331", "2.1.332"], "2.1.331");
        let (t, data, seen) = tracker(home.path());
        t.begin(&claude_run(home.path())).await;
        point_claude_at(home.path(), "2.1.332");
        let ticket = t.begin(&claude_run(home.path())).await;

        t.finish(&ticket, Err(&broken()));

        assert_eq!(claude_now(home.path()), "2.1.331", "the link is back on the previous version");
        let lines = log_lines(data.path());
        let last = lines.last().unwrap();
        assert_eq!(last["event"], "rollback");
        assert_eq!(last["from"], "2.1.332");
        assert_eq!(last["to"], "2.1.331");
        let notices = seen.lock().unwrap().clone();
        assert_eq!(notices.len(), 1, "one notice: {notices:?}");
        assert!(notices[0].contains("2.1.332") && notices[0].contains("已自動退回 2.1.331"), "{notices:?}");
        // The next turn runs on the old version and nothing is pending.
        let again = t.begin(&claude_run(home.path())).await;
        assert!(!again.is_first_on_new_version());
        t.finish(&again, Err(&broken()));
        assert_eq!(seen.lock().unwrap().len(), 1, "no second notice");
    }

    #[tokio::test]
    async fn a_limit_or_a_busy_vendor_gives_no_verdict_but_a_later_failure_does() {
        let home = claude_home(&["2.1.331", "2.1.332"], "2.1.331");
        let (t, _data, seen) = tracker(home.path());
        t.begin(&claude_run(home.path())).await;
        point_claude_at(home.path(), "2.1.332");

        let ticket = t.begin(&claude_run(home.path())).await;
        t.finish(&ticket, Err(&quota()));
        assert_eq!(claude_now(home.path()), "2.1.332", "a usage limit says nothing about the version");
        assert!(seen.lock().unwrap().is_empty());

        let ticket = t.begin(&claude_run(home.path())).await;
        assert!(ticket.is_first_on_new_version(), "still on trial");
        t.finish(&ticket, Err(&broken()));
        assert_eq!(claude_now(home.path()), "2.1.331");
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_good_first_turn_clears_the_version_for_good() {
        let home = claude_home(&["2.1.331", "2.1.332"], "2.1.331");
        let (t, _data, seen) = tracker(home.path());
        t.begin(&claude_run(home.path())).await;
        point_claude_at(home.path(), "2.1.332");
        let ticket = t.begin(&claude_run(home.path())).await;
        t.finish(&ticket, Ok(()));

        let later = t.begin(&claude_run(home.path())).await;
        assert!(!later.is_first_on_new_version());
        t.finish(&later, Err(&broken()));
        assert_eq!(claude_now(home.path()), "2.1.332", "a failure on a proven version is not the version's");
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_the_turn_that_decides_acts_when_two_start_together() {
        let home = claude_home(&["2.1.331", "2.1.332"], "2.1.331");
        let (t, _data, seen) = tracker(home.path());
        t.begin(&claude_run(home.path())).await;
        point_claude_at(home.path(), "2.1.332");
        let a = t.begin(&claude_run(home.path())).await;
        let b = t.begin(&claude_run(home.path())).await;
        assert!(a.is_first_on_new_version() && b.is_first_on_new_version());

        t.finish(&a, Ok(()));
        t.finish(&b, Err(&broken()));

        assert_eq!(claude_now(home.path()), "2.1.332");
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn without_the_previous_version_on_disk_it_only_tells_the_owner() {
        let home = claude_home(&["2.1.332"], "2.1.332");
        let (t, _data, seen) = tracker(home.path());
        // Baseline on a version whose folder is then removed by the updater.
        let dir = home.path().join(".local/share/claude/versions");
        std::fs::write(dir.join("2.1.331"), "x").unwrap();
        point_claude_at(home.path(), "2.1.331");
        t.begin(&claude_run(home.path())).await;
        point_claude_at(home.path(), "2.1.332");
        let ticket = t.begin(&claude_run(home.path())).await;
        std::fs::remove_file(dir.join("2.1.331")).unwrap();

        t.finish(&ticket, Err(&broken()));

        assert_eq!(claude_now(home.path()), "2.1.332", "nothing to go back to");
        let notices = seen.lock().unwrap().clone();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("已經不在") && notices[0].contains("維持 2.1.332"), "{notices:?}");
    }

    /// An updater that installs the bad version again is not fought: the
    /// second time it only tells the owner.
    #[tokio::test]
    async fn the_same_version_is_gone_back_from_only_once() {
        let home = claude_home(&["2.1.331", "2.1.332"], "2.1.331");
        let (t, _data, seen) = tracker(home.path());
        t.begin(&claude_run(home.path())).await;
        point_claude_at(home.path(), "2.1.332");
        let ticket = t.begin(&claude_run(home.path())).await;
        t.finish(&ticket, Err(&broken()));
        assert_eq!(claude_now(home.path()), "2.1.331");

        // The self-update puts it back.
        t.begin(&claude_run(home.path())).await;
        point_claude_at(home.path(), "2.1.332");
        let ticket = t.begin(&claude_run(home.path())).await;
        assert!(ticket.is_first_on_new_version());
        t.finish(&ticket, Err(&broken()));

        assert_eq!(claude_now(home.path()), "2.1.332", "not switched back and forth");
        let notices = seen.lock().unwrap().clone();
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[1].contains("已經退回過一次"), "{notices:?}");
    }

    fn fake_cli(dir: &Path, name: &str, version_line: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\necho '{version_line}'\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn path_env(dirs: &[&Path]) -> EnvLookup {
        let joined = std::env::join_paths(dirs).unwrap().to_string_lossy().to_string();
        env_of(&[("PATH", joined)])
    }

    fn env_of(pairs: &[(&str, String)]) -> EnvLookup {
        let map: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        Arc::new(move |k| map.get(k).cloned())
    }

    fn tracker_with(data: &Path, home: &Path) -> (CliVersions, Arc<Mutex<Vec<String>>>) {
        let t = CliVersions::new(data.to_path_buf(), home.to_path_buf());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        t.set_notifier(Arc::new(move |text| sink.lock().unwrap().push(text)));
        (t, seen)
    }

    /// Replace `name` in `dir` by a new file (new inode, different size).
    fn swap_cli(dir: &Path, name: &str, version_line: &str) {
        let tmp = dir.join(format!(".{name}.new"));
        fake_cli(dir, &format!(".{name}.new"), version_line);
        std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
        std::fs::rename(&tmp, dir.join(name)).unwrap();
    }

    /// A bare `claude` is the first one on `PATH`, like `Command::new` finds it:
    /// another one in front of the home link is not tracked, the link in front is.
    #[tokio::test]
    async fn a_claude_that_is_not_the_home_link_is_not_tracked() {
        let home = claude_home(&["2.1.331"], "2.1.331");
        let other = tempdir().unwrap();
        fake_cli(other.path(), "claude", "other");
        let home_bin = home.path().join(".local/bin");
        let bare = CliRun { vendor: Vendor::Claude, program: PathBuf::from("claude"), runs_installed: Some(true) };

        let data = tempdir().unwrap();
        let other_first = CliVersions::new(data.path().to_path_buf(), home.path().to_path_buf())
            .with_env(path_env(&[other.path(), &home_bin]));
        assert_eq!(other_first.installed_version(&bare).await, None, "the one that runs is elsewhere");
        assert!(!other_first.begin(&bare).await.is_first_on_new_version());
        assert!(!data.path().join(STATE_FILE).exists(), "nothing was recorded for it");

        // The link has to be executable to be "found": make it a real file.
        let tmp = tempdir().unwrap();
        let home2 = tmp.path();
        std::fs::create_dir_all(home2.join(".local/share/claude/versions")).unwrap();
        std::fs::create_dir_all(home2.join(".local/bin")).unwrap();
        let real = home2.join(".local/share/claude/versions/2.1.331");
        fake_cli(&home2.join(".local/share/claude/versions"), "2.1.331", "x");
        symlink(&real, home2.join(".local/bin/claude")).unwrap();
        let data2 = tempdir().unwrap();
        let home_first = CliVersions::new(data2.path().to_path_buf(), home2.to_path_buf())
            .with_env(path_env(&[&home2.join(".local/bin"), other.path()]));
        assert_eq!(home_first.installed_version(&bare).await.as_deref(), Some("2.1.331"));
    }

    /// A program named by path is tracked only when it is the home link itself.
    #[tokio::test]
    async fn a_claude_named_by_path_is_tracked_only_when_it_is_the_home_link() {
        let home = claude_home(&["2.1.331"], "2.1.331");
        let data = tempdir().unwrap();
        let t = CliVersions::new(data.path().to_path_buf(), home.path().to_path_buf());
        let elsewhere = CliRun { vendor: Vendor::Claude, program: "/opt/claude/bin/claude".into(), runs_installed: Some(true) };
        assert_eq!(t.installed_version(&elsewhere).await, None);
        assert_eq!(t.installed_version(&claude_run(home.path())).await.as_deref(), Some("2.1.331"));
    }

    /// The version is asked of the program the dispatcher starts, found on
    /// `PATH` when it is a bare name.
    #[tokio::test]
    async fn the_version_is_asked_of_the_program_the_dispatcher_starts() {
        let home = tempdir().unwrap();
        let bin = tempdir().unwrap();
        let first = tempdir().unwrap();
        fake_cli(bin.path(), "elsewhere-codex", "codex-cli 7.7.7");
        fake_cli(first.path(), "codex", "codex-cli 1.1.1");
        let data = tempdir().unwrap();
        let t = CliVersions::new(data.path().to_path_buf(), home.path().to_path_buf())
            .with_env(path_env(&[first.path(), bin.path()]));
        assert_eq!(t.installed_version(&codex_run(bin.path().join("elsewhere-codex"), Some(true))).await.as_deref(), Some("7.7.7"));
        let t = CliVersions::new(data.path().to_path_buf(), home.path().to_path_buf()).with_env(path_env(&[first.path()]));
        assert_eq!(t.installed_version(&codex_run("codex".into(), Some(true))).await.as_deref(), Some("1.1.1"));
        let t = CliVersions::new(data.path().to_path_buf(), home.path().to_path_buf()).with_env(path_env(&[]));
        assert_eq!(t.installed_version(&codex_run("codex".into(), Some(true))).await, None, "not on PATH");
    }

    /// Gemini's version is not tracked: no process is started and nothing is recorded.
    #[tokio::test]
    async fn gemini_is_named_but_its_version_is_not_tracked() {
        let home = tempdir().unwrap();
        let bin = tempdir().unwrap();
        let ran = bin.path().join("ran");
        let node = bin.path().join("node");
        std::fs::write(&node, format!("#!/bin/sh\necho x >> '{}'\necho 9.9.9\n", ran.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755)).unwrap();
        let data = tempdir().unwrap();
        let (t, seen) = tracker_with(data.path(), home.path());
        let run = CliRun { vendor: Vendor::Gemini, program: node, runs_installed: None };
        assert_eq!(t.installed_version(&run).await, None);
        let ticket = t.begin(&run).await;
        t.finish(&ticket, Err(&broken()));
        assert!(!ran.exists(), "no process was started to ask");
        assert!(seen.lock().unwrap().is_empty() && !data.path().join(LOG_FILE).exists());
    }

    /// Codex is read by running it and is only reported, with the reason it is
    /// not undone; a codex CLI (a process per turn) judges right after a change.
    #[tokio::test]
    async fn codex_is_recorded_and_only_reported_and_a_cli_per_turn_judges_at_once() {
        let home = tempdir().unwrap();
        let bin = tempdir().unwrap();
        fake_cli(bin.path(), "codex", "codex-cli 0.172.0");
        let data = tempdir().unwrap();
        let (t, seen) = tracker_with(data.path(), home.path());
        let run = codex_run(bin.path().join("codex"), Some(true));
        let t = t.with_cache_ttl(Duration::ZERO);

        assert_eq!(t.installed_version(&run).await.as_deref(), Some("0.172.0"));
        t.begin(&run).await;
        fake_cli(bin.path(), "codex", "codex-cli 0.173.0");
        let after = t.begin(&run).await;
        assert!(after.is_first_on_new_version(), "a codex CLI starts per turn: the first turn after the change judges");
        t.finish(&after, Err(&broken()));

        let lines = log_lines(data.path());
        let changes: Vec<(&str, &str)> =
            lines.iter().filter(|l| l["event"] == "change").map(|l| (l["from"].as_str().unwrap(), l["to"].as_str().unwrap())).collect();
        assert_eq!(changes, [("0.172.0", "0.173.0")]);
        assert!(lines.iter().all(|l| l["event"] != "rollback"), "{lines:?}");
        let notices = seen.lock().unwrap().clone();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].starts_with("codex") && notices[0].contains("不會自動退版") && notices[0].contains("維持 0.173.0"), "{notices:?}");
    }

    /// The first turn on a version is decided by the process that runs it, not
    /// by the vendor: state says A, B was installed while kage was down and the
    /// app-server it starts is B — its first failing turn is reported.
    #[tokio::test]
    async fn a_version_installed_while_kage_was_down_is_judged_on_the_new_process() {
        let home = tempdir().unwrap();
        let bin = tempdir().unwrap();
        fake_cli(bin.path(), "codex", "codex-cli 0.172.0");
        let data = tempdir().unwrap();
        {
            let (t, _) = tracker_with(data.path(), home.path());
            t.begin(&codex_run(bin.path().join("codex"), Some(true))).await;
        }
        swap_cli(bin.path(), "codex", "codex-cli 0.173.0");
        let (restarted, seen) = tracker_with(data.path(), home.path());
        let fresh = restarted.begin(&codex_run(bin.path().join("codex"), Some(true))).await;
        assert!(fresh.is_first_on_new_version());
        restarted.finish(&fresh, Err(&broken()));
        let notices = seen.lock().unwrap().clone();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("0.173.0"), "{notices:?}");
    }

    /// An app-server whose executable was replaced under it still runs the old
    /// version: no verdict, and the version stays on trial for the process that
    /// starts after the restart.
    #[tokio::test]
    async fn a_process_older_than_the_install_gives_no_verdict_until_it_is_replaced() {
        let home = tempdir().unwrap();
        let bin = tempdir().unwrap();
        fake_cli(bin.path(), "codex", "codex-cli 0.172.0");
        let data = tempdir().unwrap();
        let program = bin.path().join("codex");
        let (t, seen) = tracker_with(data.path(), home.path());
        let t = t.with_cache_ttl(Duration::ZERO);
        t.begin(&codex_run(program.clone(), Some(true))).await;
        fake_cli(bin.path(), "codex", "codex-cli 0.173.0");
        let old_process = t.begin(&codex_run(program.clone(), Some(false))).await;
        assert!(!old_process.is_first_on_new_version());
        t.finish(&old_process, Ok(()));
        let unknown = t.begin(&codex_run(program.clone(), None)).await;
        assert!(!unknown.is_first_on_new_version(), "unknown is not a verdict either");

        let fresh = t.begin(&codex_run(program, Some(true))).await;
        assert!(fresh.is_first_on_new_version(), "the success of the old process did not clear it");
        t.finish(&fresh, Err(&broken()));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_proc_exe_link_with_deleted_after_it_is_a_replaced_executable() {
        assert!(exe_link_says_replaced("/usr/lib/node_modules/codex/bin/codex (deleted)"));
        assert!(!exe_link_says_replaced("/usr/lib/node_modules/codex/bin/codex"));
        assert!(!exe_link_says_replaced("/srv/(deleted)/codex"));
    }

    /// The real thing: a copied program is started, its file removed, and the
    /// running process is read as no longer on what is installed.
    #[test]
    fn a_running_process_whose_file_was_removed_is_no_longer_on_the_installed_one() {
        let dir = tempdir().unwrap();
        let exe = dir.path().join("sleeper");
        std::fs::copy("/bin/sleep", &exe).unwrap();
        let mut child = None;
        for _ in 0..20 {
            match std::process::Command::new(&exe).arg("30").spawn() {
                Ok(c) => {
                    child = Some(c);
                    break;
                }
                // Another test forking while the copy was open.
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
        let mut child = child.expect("start the copy");
        let pid = child.id();
        assert_eq!(process_runs_installed(pid, &exe), Some(true));
        std::fs::remove_file(&exe).unwrap();
        let seen = process_runs_installed(pid, &exe);
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(seen, Some(false));
        assert_eq!(process_runs_installed(pid, &exe), None, "a process that is gone cannot be told");
    }

    #[test]
    fn only_a_replaced_child_with_the_program_name_counts() {
        let replaced = vec!["/opt/pkg/vendor/bin/codex (deleted)".to_string()];
        assert!(replaced_namesake(&replaced, "codex"));
        assert!(!replaced_namesake(&replaced, "gemini"), "別的程式的子行程不算");
        let tool = vec!["/usr/bin/bash (deleted)".to_string()];
        assert!(!replaced_namesake(&tool, "codex"), "工具指令的程式被換掉不代表 codex 舊了");
        let fresh = vec!["/opt/pkg/vendor/bin/codex".to_string()];
        assert!(!replaced_namesake(&fresh, "codex"));
    }

    /// The launcher case for real: a shell stays the parent and runs a copied
    /// program as its child; removing the child's file is seen through the
    /// launcher's pid, and only under the program's own name.
    #[test]
    fn a_launcher_whose_program_child_was_replaced_is_not_on_the_installed_one() {
        let dir = tempdir().unwrap();
        let exe = dir.path().join("codex");
        std::fs::copy("/bin/sleep", &exe).unwrap();
        let real = std::fs::canonicalize(&exe).unwrap();
        let script = format!("{} 30; :", exe.display());
        // The child is the shell's own fork until it has exec'd the copy, so
        // wait for the copy itself; that exec can also fail while another
        // test's fork holds the copy open, so start again when it never comes.
        let runs_copy = |pid: u32| {
            child_pids(pid)
                .iter()
                .any(|c| std::fs::read_link(format!("/proc/{c}/exe")).is_ok_and(|l| l == real))
        };
        let mut launcher = None;
        for _ in 0..10 {
            let Ok(mut c) = std::process::Command::new("/bin/sh").arg("-c").arg(&script).spawn() else {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            };
            let deadline = Instant::now() + Duration::from_secs(3);
            while !runs_copy(c.id()) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            if runs_copy(c.id()) {
                launcher = Some(c);
                break;
            }
            let _ = c.kill();
            let _ = c.wait();
        }
        let mut launcher = launcher.expect("start the launcher with the copy as its child");
        let pid = launcher.id();
        let children = child_pids(pid);
        let before = process_runs_installed(pid, Path::new("codex"));
        std::fs::remove_file(&exe).unwrap();
        let seen = process_runs_installed(pid, Path::new("codex"));
        let other = process_runs_installed(pid, Path::new("gemini"));
        for c in &children {
            let _ = std::process::Command::new("kill").arg(c.to_string()).status();
        }
        let _ = launcher.kill();
        let _ = launcher.wait();
        assert_eq!(children.len(), 1, "launcher 底下要有一個子行程");
        assert_eq!(before, Some(true));
        assert_eq!(seen, Some(false), "子行程的程式檔被換掉＝這個行程還在舊版");
        assert_eq!(other, Some(true));
    }

    /// A cached version is only the answer of the file it was read from: the
    /// CLI replaced inside the cache window is read again, and the first turn
    /// that fails on it is its own, not the old version's.
    #[tokio::test]
    async fn a_cli_replaced_inside_the_cache_window_is_read_again() {
        let home = tempdir().unwrap();
        let bin = tempdir().unwrap();
        fake_cli(bin.path(), "codex", "codex-cli 0.172.0");
        let data = tempdir().unwrap();
        let (t, seen) = tracker_with(data.path(), home.path());
        let t = t.with_cache_ttl(Duration::from_secs(300));
        let run = codex_run(bin.path().join("codex"), Some(true));
        t.begin(&run).await;
        t.begin(&run).await;
        swap_cli(bin.path(), "codex", "codex-cli 0.173.0");

        let ticket = t.begin(&run).await;
        assert!(ticket.is_first_on_new_version(), "the new file was asked, not the cache");
        t.finish(&ticket, Err(&broken()));
        assert!(seen.lock().unwrap()[0].contains("0.173.0"));
    }

    /// While the file is the same the answer is kept: one process for turns
    /// that arrive together.
    #[tokio::test]
    async fn turns_arriving_together_start_one_version_probe() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempdir().unwrap();
        let bin = tempdir().unwrap();
        let count = bin.path().join("runs");
        let script = bin.path().join("codex");
        std::fs::write(&script, format!("#!/bin/sh\necho x >> '{}'\nsleep 1\necho 0.53.1\n", count.display())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let data = tempdir().unwrap();
        let t = Arc::new(CliVersions::new(data.path().to_path_buf(), home.path().to_path_buf()).with_cache_ttl(Duration::from_secs(300)));
        let run = codex_run(script, Some(true));
        let (a, b) = tokio::join!(t.installed_version(&run), t.installed_version(&run));
        assert_eq!((a.as_deref(), b.as_deref()), (Some("0.53.1"), Some("0.53.1")));
        assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 1);
    }

    fn is_alive(pid: u32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => !stat.contains(") Z"),
            Err(_) => false,
        }
    }

    /// A version command that hangs is killed with everything it started, and
    /// the turn goes on without waiting for it.
    #[tokio::test]
    async fn a_hung_version_command_is_killed_with_what_it_started() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempdir().unwrap();
        let bin = tempdir().unwrap();
        let pids = bin.path().join("pids");
        let script = bin.path().join("codex");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho $$ > '{p}'\nsleep 60 &\necho $! >> '{p}'\nsleep 60\n", p = pids.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let data = tempdir().unwrap();
        let t = CliVersions::new(data.path().to_path_buf(), home.path().to_path_buf()).with_command_timeout(Duration::from_millis(300));

        let started = Instant::now();
        let ticket = t.begin(&codex_run(script, Some(true))).await;
        assert!(started.elapsed() < Duration::from_secs(3), "the turn did not wait for a hung command");
        assert!(!ticket.is_first_on_new_version());

        let pids: Vec<u32> = std::fs::read_to_string(&pids).unwrap().lines().map(|l| l.trim().parse().unwrap()).collect();
        assert_eq!(pids.len(), 2, "the command and what it started");
        let deadline = Instant::now() + Duration::from_secs(2);
        while pids.iter().any(|p| is_alive(*p)) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        for pid in &pids {
            assert!(!is_alive(*pid), "process {pid} outlived its command");
        }
    }

    /// The update button's mark is tied to the version the updater left. An
    /// updater that found nothing new leaves no mark; one that changed the
    /// version names itself, but only for that version.
    #[tokio::test]
    async fn the_update_button_is_named_only_for_the_version_it_installed() {
        // The button changed nothing; a later self-update is "observed".
        let home = claude_home(&["2.1.331", "2.1.332", "2.1.333"], "2.1.331");
        let (t, data, _) = tracker(home.path());
        t.begin(&claude_run(home.path())).await;
        t.note_updater_ran_on(Vendor::Claude).await;
        point_claude_at(home.path(), "2.1.332");
        t.begin(&claude_run(home.path())).await;
        assert_eq!(log_lines(data.path()).last().unwrap()["how"], "observed");

        // The button really changed it: named, even if a turn in between saw nothing new.
        point_claude_at(home.path(), "2.1.333");
        t.note_updater_ran_on(Vendor::Claude).await;
        t.begin(&claude_run(home.path())).await;
        assert_eq!(log_lines(data.path()).last().unwrap()["how"], "update-button");

        // A mark for a version the link then moved past is not the next change's.
        let home = claude_home(&["2.1.331", "2.1.332", "2.1.333"], "2.1.331");
        let (t, data, _) = tracker(home.path());
        t.begin(&claude_run(home.path())).await;
        point_claude_at(home.path(), "2.1.332");
        t.note_updater_ran_on(Vendor::Claude).await;
        point_claude_at(home.path(), "2.1.333");
        t.begin(&claude_run(home.path())).await;
        assert_eq!(log_lines(data.path()).last().unwrap()["how"], "observed");
    }

    /// A turn that sees no change leaves the mark for the one that does.
    #[tokio::test]
    async fn the_update_button_mark_waits_for_the_turn_that_sees_the_change() {
        let home = claude_home(&["2.1.331", "2.1.332"], "2.1.331");
        let (t, data, _) = tracker(home.path());
        t.begin(&claude_run(home.path())).await;
        point_claude_at(home.path(), "2.1.332");
        t.note_updater_ran_on(Vendor::Claude).await;
        // Another reader moved nothing: the state still says 2.1.331 and
        // the link 2.1.332, so the next turn sees the change.
        t.begin(&claude_run(home.path())).await;
        assert_eq!(log_lines(data.path()).last().unwrap()["how"], "update-button");
    }

    #[test]
    fn notices_raised_before_the_owner_topic_is_known_are_kept_and_sent_once_it_is() {
        let data = tempdir().unwrap();
        let t = CliVersions::new(data.path().to_path_buf(), PathBuf::from("/nonexistent"));
        t.notify("early".into());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        t.set_notifier(Arc::new(move |text| sink.lock().unwrap().push(text)));
        t.notify("late".into());
        assert_eq!(*seen.lock().unwrap(), vec!["early".to_string(), "late".to_string()]);
    }

    #[test]
    fn version_lines_are_read_whatever_the_cli_prints_around_them() {
        assert_eq!(parse_version_line("codex-cli 0.172.0\n").as_deref(), Some("0.172.0"));
        assert_eq!(parse_version_line("0.53.1").as_deref(), Some("0.53.1"));
        assert_eq!(parse_version_line("\n  tool v1 2.0.0-beta.1 \n").as_deref(), Some("2.0.0-beta.1"));
        assert_eq!(parse_version_line("no version here\n"), None);
        assert_eq!(parse_version_line(""), None);
    }

    #[test]
    fn only_a_failure_of_the_process_blames_the_binary() {
        assert!(failure_blames_the_binary(&broken()));
        assert!(failure_blames_the_binary(&DispatchError::NoOutput { agent: "a".into(), vendor: None }));
        assert!(!failure_blames_the_binary(&quota()));
        assert!(!failure_blames_the_binary(&DispatchError::Timeout("a".into())));
        assert!(!failure_blames_the_binary(&DispatchError::Cancelled("a".into())));
        assert!(!failure_blames_the_binary(&DispatchError::StopUnconfirmed { agent: "a".into(), message: "m".into() }));
        assert!(!failure_blames_the_binary(&DispatchError::UpstreamBusy {
            agent: "a".into(),
            vendor: "claude".into(),
            category: "overloaded".into(),
            attempts: 3,
            status: Some(529),
        }));
    }

    #[test]
    fn a_link_is_read_by_the_name_of_what_it_points_at_and_only_a_version_counts() {
        let home = claude_home(&["2.1.332", "latest"], "2.1.332");
        assert_eq!(linked_version(&home.path().join(".local/bin/claude")).as_deref(), Some("2.1.332"));
        point_claude_at(home.path(), "latest");
        assert_eq!(linked_version(&home.path().join(".local/bin/claude")), None);
        assert_eq!(linked_version(&home.path().join(".local/bin/missing")), None);
    }

    /// A link that points by a relative path is moved back the same way.
    #[test]
    fn a_relative_link_is_moved_back_too() {
        let home = tempdir().unwrap();
        let versions = home.path().join("v");
        std::fs::create_dir_all(&versions).unwrap();
        std::fs::write(versions.join("1.0.0"), "").unwrap();
        std::fs::write(versions.join("1.1.0"), "").unwrap();
        let link = home.path().join("claude");
        symlink("v/1.1.0", &link).unwrap();
        relink_previous(&link, "1.0.0").unwrap();
        assert_eq!(linked_version(&link).as_deref(), Some("1.0.0"));
        assert!(relink_previous(&link, "0.9.0").is_err());
        assert_eq!(linked_version(&link).as_deref(), Some("1.0.0"), "a refused move leaves the link alone");
    }


    /// An updater moved the link on while the failing turn ran: the link no
    /// longer names the version that failed, and is left alone.
    #[tokio::test]
    async fn a_link_that_moved_on_meanwhile_is_not_taken_back() {
        let home = claude_home(&["2.1.331", "2.1.332", "2.1.333"], "2.1.331");
        let (t, _data, seen) = tracker(home.path());
        t.begin(&claude_run(home.path())).await;
        point_claude_at(home.path(), "2.1.332");
        let ticket = t.begin(&claude_run(home.path())).await;
        point_claude_at(home.path(), "2.1.333");

        t.finish(&ticket, Err(&broken()));

        assert_eq!(claude_now(home.path()), "2.1.333");
        let notices = seen.lock().unwrap().clone();
        assert!(notices[0].contains("2.1.333") && notices[0].contains("不動它"), "{notices:?}");
    }

    #[test]
    fn a_stale_session_or_an_unknown_model_does_not_blame_the_binary() {
        let backend = |m: &str| DispatchError::Backend { agent: "a".into(), message: m.into() };
        assert!(!failure_blames_the_binary(&backend("stale claude session: resumed conversation no longer exists")));
        assert!(!failure_blames_the_binary(&backend("API Error 404: model_not_found")));
        assert!(failure_blames_the_binary(&backend("process exited 1")));
    }

    #[test]
    fn a_call_inside_a_string_is_not_a_call() {
        let real = "tokio::spawn(async move {\n    kage::startup_notify::send(&bot, 1, 2, &text).await;\n});";
        let fake = "tokio::spawn(async move {\n    tracing::info!(\"startup_notify::send(\");\n});";
        assert!(has_call(real, "startup_notify::send("));
        assert!(!has_call(fake, "startup_notify::send("));
    }

    /// `needle` appears as code: on its line, nothing quoted comes before it.
    fn has_call(src: &str, needle: &str) -> bool {
        src.lines().any(|l| l.find(needle).is_some_and(|at| !l[..at].contains('"')))
    }

    /// Wiring: kage has to create the tracker, give it to the router, and
    /// point its notices at the owner's topic — a tracker nothing starts
    /// records nothing.
    #[test]
    fn kage_starts_the_tracker_and_gives_it_to_the_router_and_the_owner_topic() {
        let main = production_of(include_str!("../main.rs"));
        let install = main.find(&["cli_version::", "install(&data_dir)"].concat()).expect("main 要建立版本追蹤");
        let router = main.find("DispatcherRouter::new(").expect("router");
        let with = main.find(&[".with_cli_", "versions("].concat()).expect("router 要拿到追蹤器");
        let notice = main.find(&[".set_", "notifier("].concat()).expect("通知要接到 owner 的話題");
        assert!(install < router && router < with, "先建立、再交給 router");
        assert!(notice > with);
        let send = &main[notice..notice + 600];
        assert!(has_call(send, &["startup_notify", "::send("].concat()), "通知要真的送出去（不是寫在字串裡）：{send}");
        let update = production_of(include_str!("vendor_update.rs"));
        assert!(
            has_call(&update, &["cli_version::", "note_updater_ran("].concat()),
            "更新按鈕要真的告訴追蹤器是它換的版（不是寫在字串裡）"
        );
    }

    /// The guard above has to fail on the reviewer's mutation: the call
    /// replaced by a log line that spells it.
    #[test]
    fn the_update_button_guard_fails_when_the_call_is_only_a_log_line() {
        let needle = ["cli_version::", "note_updater_ran("].concat();
        let real = format!("    if ran {{\n        crate::bot::{needle}vendor).await;\n    }}");
        let mutant = format!("    if ran {{\n        tracing::info!(\"{needle}\");\n    }}");
        assert!(has_call(&real, &needle));
        assert!(!has_call(&mutant, &needle));
    }

    fn production_of(src: &str) -> String {
        let cut = src.find(&["#[cfg", "(test)]"].concat()).unwrap_or(src.len());
        src[..cut].lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n")
    }
}
