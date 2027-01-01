//! 排程醒來前，先用程式檢查的條件（`wait=`）。
//!
//! `[KAGE_SCHEDULE: in=10m, wait=file:/srv/out/done, wait=idle:writer, wait=job:#12, do=…]`
//! 到點時，kage 先看這些條件是不是全部成立。有一個不成立，就把這個排程往後延
//! [`RECHECK_AFTER`]、記一行 log——不叫模型、不發訊息；全部成立才照常開回合。
//! 依賴好了沒是確定的事，交給程式判斷；模型只在真的要做事時才被叫醒。
//!
//! 三種條件：
//! - `file:<絕對路徑>`：這個檔案（或資料夾）存在。
//! - `idle:<agent>`：這個 agent 現在沒有進行中的回合——有人正在跟它對話、或
//!   它有排程回合在飛（排隊中也算），都算忙。
//! - `job:#<排程號>`：這個一次性排程已經觸發過，而且那一回合已經結束（看
//!   `fired_at`，回合結束後才蓋）。找不到這個號碼＝不成立。週期性的排程不能
//!   等：它每次一開始就記 `last_run`（被跳過也記），分不出「這次跑完」；工作
//!   清單也不能等：它在背景跑，`fired_at` 啟動後就蓋了。排的時候寫這兩種的
//!   號碼會被退回；手改 schedule.yaml 寫上去的就一直不成立，12 小時後在原話題
//!   通知一次。
//!
//! 只有一次性（`once_at`）排程能延後；其他種類帶了 `wait` 會照常觸發並記警告，
//! 不會因為條件寫在不適用的地方就整個不跑。

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{CronJob, CronStore, Schedule};

/// 條件不成立時，往後延多久再看一次。
pub const RECHECK_AFTER: chrono::Duration = chrono::Duration::minutes(5);

/// 一個 `wait=` 條件。schedule.yaml 裡跟 marker 用同一種寫法（`"file:/x"`、
/// `"idle:writer"`、`"job:#12"`），手改的檔案也走同一個解析。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum WaitCond {
    /// 這個路徑存在。
    File(String),
    /// 這個 agent 沒有進行中的回合。
    Idle(String),
    /// 這個排程已經觸發、而且回合結束了。
    Job(u32),
}

impl WaitCond {
    /// `file:/x`、`idle:writer`、`job:#12`（`job:12` 也收）。錯誤訊息是給
    /// agent 看的中文，說明怎麼寫才對。
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        if let Some(path) = raw.strip_prefix("file:") {
            let path = path.trim();
            // kage checks from its own working directory, not the agent's, so
            // only an absolute path means the same file to both.
            if !path.starts_with('/') {
                return Err(format!("file: 要寫絕對路徑（/ 開頭），收到 {path:?}"));
            }
            return Ok(Self::File(path.to_string()));
        }
        if let Some(agent) = raw.strip_prefix("idle:") {
            let agent = agent.trim();
            if agent.is_empty() {
                return Err("idle: 後面要寫 agent 名稱，例如 idle:writer".into());
            }
            return Ok(Self::Idle(agent.to_string()));
        }
        if let Some(id) = raw.strip_prefix("job:") {
            return id
                .trim()
                .trim_start_matches('#')
                .trim()
                .parse::<u32>()
                .map(Self::Job)
                .map_err(|_| format!("job: 後面要寫排程號，例如 job:#12，收到 {raw:?}"));
        }
        Err(format!(
            "看不懂 {raw:?}：只收 file:<絕對路徑>、idle:<agent>、job:#<排程號>"
        ))
    }

    /// 寫回 marker／schedule.yaml 的樣子，也用在 log。
    pub fn as_marker(&self) -> String {
        match self {
            Self::File(p) => format!("file:{p}"),
            Self::Idle(a) => format!("idle:{a}"),
            Self::Job(id) => format!("job:#{id}"),
        }
    }

    /// 給人看的說法（/joblist、還在等的通知）。
    pub fn plain(&self) -> String {
        match self {
            Self::File(p) => format!("檔案 {p} 出現"),
            Self::Idle(a) => format!("{a} 沒在忙"),
            Self::Job(id) => format!("#{id} 跑完"),
        }
    }
}

impl TryFrom<String> for WaitCond {
    type Error = String;
    fn try_from(raw: String) -> Result<Self, String> {
        Self::parse(&raw)
    }
}

impl From<WaitCond> for String {
    fn from(c: WaitCond) -> String {
        c.as_marker()
    }
}

/// 檢查當下的事實：誰在忙、哪些排程已經跑完。檔案存不存在直接看檔案系統。
#[derive(Debug, Default, Clone)]
pub struct Facts {
    /// 有回合在進行（或排程回合在飛）的 agent。
    pub busy_agents: HashSet<String>,
    /// 已經觸發、回合也結束的一次性排程號。
    pub finished_jobs: HashSet<u32>,
}

impl Facts {
    /// 這一個條件現在成立嗎？
    pub fn holds(&self, cond: &WaitCond) -> bool {
        match cond {
            WaitCond::File(path) => exists(path),
            WaitCond::Idle(agent) => !self.busy_agents.contains(agent),
            WaitCond::Job(id) => self.finished_jobs.contains(id),
        }
    }
}

/// 還沒成立的條件（照寫的順序）；空的＝可以開回合。
pub fn unmet(conds: &[WaitCond], facts: &Facts) -> Vec<WaitCond> {
    conds.iter().filter(|c| !facts.holds(c)).cloned().collect()
}

/// 已經觸發、回合也結束的一次性排程號。跑完超過 [`super::DONE_RETENTION`]
/// 的已經搬進 `cron/archive/`，也算在內——等它的排程不能因為它被歸檔就永遠
/// 等下去。
pub fn finished_jobs(store: &CronStore) -> HashSet<u32> {
    let mut done = archived_fired(&store.root);
    done.extend(store.jobs.iter().filter(|j| ended_one_off(j)).filter_map(|j| j.id));
    // A skipped one-off is stamped fired so the loop leaves it alone, but its
    // work was never done: whoever waits on it keeps waiting.
    done.retain(|id| !store.state.skipped.contains(id));
    done
}

/// 一次性排程、而且觸發的那一回合已經結束：`fired_at` 是回合結束後才蓋的
/// ——重啟砍掉的回合有 `last_run`、沒有 `fired_at`，會被重跑。週期性的不算：
/// 它的 `last_run` 一開始就寫、被跳過也寫，分不出這次跑完了沒。工作清單也
/// 不算：它在背景一項一項跑，`fired_at` 在啟動後就蓋了。
fn ended_one_off(job: &CronJob) -> bool {
    matches!(job.schedule, Schedule::OnceAt(_)) && job.worklist.is_none() && job.fired_at.is_some()
}

/// 歸檔裡真的觸發過的排程號（手動停用、沒觸發就歸檔的不算）。讀不到或解析
/// 不了的檔案略過並記警告：寧可多等，不可把沒跑的當成跑完。
fn archived_fired(root: &Path) -> HashSet<u32> {
    let Ok(entries) = std::fs::read_dir(root.join("archive")) else {
        return HashSet::new();
    };
    let mut ids = HashSet::new();
    for path in entries.flatten().map(|e| e.path()) {
        let is_done_file = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("done-") && n.ends_with(".yaml"));
        if !is_done_file {
            continue;
        }
        let parsed = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_yaml::from_str::<super::ScheduleFile>(&raw).ok());
        match parsed {
            Some(file) => ids.extend(file.jobs.iter().filter(|j| ended_one_off(j)).filter_map(|j| j.id)),
            None => tracing::warn!(
                target: "kage::cron",
                path = %path.display(),
                "archive file unreadable — its jobs do not count as finished for wait=job:"
            ),
        }
    }
    ids
}

/// 容量閘門檻（自訂、待 owner 定）：排程回合在飛數之外，機器的 CPU／記憶體
/// 壓力（`/proc/pressure/*` 的 `some avg60`，百分比）與可用記憶體。任一超標，
/// 一次性的模型回合排程就跟 `wait=` 不成立一樣延 [`RECHECK_AFTER`]。
pub const MAX_CPU_SOME_AVG60: f64 = 60.0;
/// 見 [`MAX_CPU_SOME_AVG60`]。
pub const MAX_MEMORY_SOME_AVG60: f64 = 10.0;
/// 見 [`MAX_CPU_SOME_AVG60`]（kB，`/proc/meminfo` 的單位）。
pub const MIN_MEM_AVAILABLE_KB: u64 = 1_536 * 1024;

/// 等超過這麼久還沒開始，在原話題通知一次。
pub const WAIT_NOTICE_AFTER: chrono::Duration = chrono::Duration::hours(12);

/// 觸發當下的機器負載。讀不到的欄位是 `None`，不算超標——量不到不能變成
/// 排程永遠不跑。
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Load {
    /// 現在在飛（排隊或在跑）的排程模型回合數。
    pub model_turns: u32,
    /// `/proc/pressure/cpu` 的 `some avg60`。
    pub cpu_some_avg60: Option<f64>,
    /// `/proc/pressure/memory` 的 `some avg60`。
    pub memory_some_avg60: Option<f64>,
    /// `/proc/meminfo` 的 `MemAvailable`（kB）。
    pub mem_available_kb: Option<u64>,
}

impl Load {
    /// 從 `proc_root`（正式是 `/proc`，測試給假的資料夾）讀壓力與記憶體。
    pub fn read(proc_root: &Path, model_turns: u32) -> Self {
        let read = |rel: &str| std::fs::read_to_string(proc_root.join(rel)).ok();
        Self {
            model_turns,
            cpu_some_avg60: read("pressure/cpu").as_deref().and_then(psi_some_avg60),
            memory_some_avg60: read("pressure/memory").as_deref().and_then(psi_some_avg60),
            mem_available_kb: read("meminfo").as_deref().and_then(mem_available_kb),
        }
    }

    /// 超標的項目（給 log 與通知看的中文）；空的＝容量夠。
    pub fn over(&self, max_turns: u32) -> Vec<String> {
        let mut why = Vec::new();
        if self.model_turns >= max_turns {
            why.push(format!("排程回合已有 {} 個在跑（上限 {max_turns}）", self.model_turns));
        }
        if let Some(v) = self.cpu_some_avg60.filter(|v| *v >= MAX_CPU_SOME_AVG60) {
            why.push(format!("CPU 壓力 {v:.1}%（上限 {MAX_CPU_SOME_AVG60}%）"));
        }
        if let Some(v) = self.memory_some_avg60.filter(|v| *v >= MAX_MEMORY_SOME_AVG60) {
            why.push(format!("記憶體壓力 {v:.1}%（上限 {MAX_MEMORY_SOME_AVG60}%）"));
        }
        if let Some(kb) = self.mem_available_kb.filter(|kb| *kb < MIN_MEM_AVAILABLE_KB) {
            why.push(format!(
                "可用記憶體 {} MB（至少 {} MB）",
                kb / 1024,
                MIN_MEM_AVAILABLE_KB / 1024
            ));
        }
        why
    }
}

/// `some avg10=0.20 avg60=0.14 avg300=0.42 total=…` 的 avg60。
fn psi_some_avg60(text: &str) -> Option<f64> {
    text.lines()
        .find(|l| l.starts_with("some "))?
        .split_whitespace()
        .find_map(|kv| kv.strip_prefix("avg60="))?
        .parse()
        .ok()
}

/// `MemAvailable:    8395228 kB` 的數字。
fn mem_available_kb(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// 排的當下檢查 `job:#id` 等不等得到：還在排程裡的一次性排程，或歸檔裡真的
/// 觸發過的。等不到的回給 agent 看的中文原因。
pub fn awaitable_job(store: &CronStore, id: u32) -> Result<(), String> {
    match store.jobs.iter().find(|j| j.id == Some(id)) {
        Some(job) if job.worklist.is_some() => Err(format!(
            "job:#{id} 是工作清單：它在背景一項一項跑，排程這邊只知道它開始了、不知道整份做完沒——要等它的結果，改用 wait=file: 等它寫出來的檔案；這則沒有排進去"
        )),
        Some(job) if matches!(job.schedule, Schedule::OnceAt(_)) => Ok(()),
        Some(_) => Err(format!(
            "job:#{id} 是週期性的排程：它每次一開始就算跑過，分不出「這次跑完」，只能等一次性的排程——這則沒有排進去"
        )),
        None if archived_fired(&store.root).contains(&id) => Ok(()),
        None => Err(format!(
            "job:#{id} 找不到這個排程號（不在排程裡，歸檔裡也沒有跑過的紀錄），等下去永遠不會開始——這則沒有排進去"
        )),
    }
}

/// 一次性的排程才能延後；其他種類的 `wait` 不生效。
pub fn deferrable(schedule: &Schedule) -> bool {
    matches!(schedule, Schedule::OnceAt(_))
}

/// 這個排程「到期」的時間點，用來查當天有沒有被設跳過。一次性排程用它原定的
/// 時間（服務停機、隔天才補跑時，原定那天的跳過才不會漏）；時間在未來或讀不
/// 懂、或不是一次性＝用 `now`。
pub fn due_time(schedule: &Schedule, now: chrono::DateTime<chrono::Utc>) -> chrono::DateTime<chrono::Utc> {
    match schedule {
        Schedule::OnceAt(at) => match super::parse_once_at(at) {
            Ok(t) if t < now => t,
            _ => now,
        },
        _ => now,
    }
}

/// 路徑存在（檔案或資料夾）。
fn exists(path: &str) -> bool {
    Path::new(path).exists()
}

#[cfg(test)]
pub(crate) mod tests {
    #[test]
    fn a_one_off_is_due_at_its_own_time_when_that_has_passed() {
        use crate::cron::Schedule;
        let now: chrono::DateTime<chrono::Utc> = "2026-11-30T10:00:00Z".parse().unwrap();
        let past = Schedule::OnceAt("2026-11-28T23:59:00+08:00".into());
        assert_eq!(super::due_time(&past, now), "2026-11-28T15:59:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap());
        let future = Schedule::OnceAt("2026-12-01T08:00:00+08:00".into());
        assert_eq!(super::due_time(&future, now), now);
        assert_eq!(super::due_time(&Schedule::OnceAt("garbage".into()), now), now);
        assert_eq!(super::due_time(&Schedule::DailyAt("08:00".into()), now), now);
    }

    #[test]
    fn plain_words_say_what_is_awaited() {
        assert_eq!(WaitCond::File("/tmp/done".into()).plain(), "檔案 /tmp/done 出現");
        assert_eq!(WaitCond::Idle("寫手".into()).plain(), "寫手 沒在忙");
        assert_eq!(WaitCond::Job(12).plain(), "#12 跑完");
    }

    use super::*;

    #[test]
    fn the_three_kinds_parse() {
        assert_eq!(WaitCond::parse("file:/srv/out/done").unwrap(), WaitCond::File("/srv/out/done".into()));
        assert_eq!(WaitCond::parse("idle:writer").unwrap(), WaitCond::Idle("writer".into()));
        assert_eq!(WaitCond::parse("job:#12").unwrap(), WaitCond::Job(12));
        assert_eq!(WaitCond::parse("job:12").unwrap(), WaitCond::Job(12));
        assert_eq!(WaitCond::parse("  idle: writer ").unwrap(), WaitCond::Idle("writer".into()));
    }

    #[test]
    fn a_relative_or_home_path_is_refused_with_a_reason() {
        for raw in ["file:out/done", "file:~/out/done", "file:"] {
            let why = WaitCond::parse(raw).unwrap_err();
            assert!(why.contains("絕對路徑"), "{raw}: {why}");
        }
    }

    #[test]
    fn an_unknown_kind_or_bad_number_is_refused() {
        assert!(WaitCond::parse("idle:").unwrap_err().contains("agent"));
        assert!(WaitCond::parse("job:#abc").unwrap_err().contains("排程號"));
        let why = WaitCond::parse("time:10:00").unwrap_err();
        assert!(why.contains("file:") && why.contains("idle:") && why.contains("job:"), "{why}");
    }

    #[test]
    fn yaml_uses_the_marker_spelling_both_ways() {
        let conds = vec![WaitCond::File("/a/b".into()), WaitCond::Idle("writer".into()), WaitCond::Job(7)];
        let yaml = serde_yaml::to_string(&conds).unwrap();
        assert!(yaml.contains("file:/a/b") && yaml.contains("idle:writer") && yaml.contains("job:#7"), "{yaml}");
        let back: Vec<WaitCond> = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(back, conds);
        assert!(serde_yaml::from_str::<Vec<WaitCond>>("- \"file:relative\"").is_err(), "手改壞的也要擋");
    }

    #[test]
    fn a_file_condition_follows_the_file_system() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("done");
        let cond = WaitCond::File(path.to_string_lossy().into_owned());
        let facts = Facts::default();
        assert!(!facts.holds(&cond), "還沒有檔案");
        std::fs::write(&path, "ok").unwrap();
        assert!(facts.holds(&cond), "有了就成立");
    }

    #[test]
    fn an_idle_condition_fails_while_the_agent_is_busy() {
        let mut facts = Facts::default();
        let cond = WaitCond::Idle("writer".into());
        assert!(facts.holds(&cond));
        facts.busy_agents.insert("writer".into());
        assert!(!facts.holds(&cond));
        assert!(facts.holds(&WaitCond::Idle("reader".into())), "別的 agent 忙不相干");
    }

    #[test]
    fn a_job_condition_needs_that_job_finished() {
        let mut facts = Facts::default();
        assert!(!facts.holds(&WaitCond::Job(12)));
        facts.finished_jobs.insert(12);
        assert!(facts.holds(&WaitCond::Job(12)));
        assert!(!facts.holds(&WaitCond::Job(13)));
    }

    #[test]
    fn unmet_lists_every_failing_condition_in_order() {
        let mut facts = Facts::default();
        facts.busy_agents.insert("writer".into());
        facts.finished_jobs.insert(3);
        let conds = vec![
            WaitCond::Job(9),
            WaitCond::Idle("writer".into()),
            WaitCond::Job(3),
            WaitCond::Idle("reader".into()),
        ];
        assert_eq!(unmet(&conds, &facts), vec![WaitCond::Job(9), WaitCond::Idle("writer".into())]);
        assert!(unmet(&[], &facts).is_empty(), "沒有條件就是可以開");
    }

    fn store_with(dir: &Path, yaml: &str) -> CronStore {
        let cron = dir.join("cron");
        std::fs::create_dir_all(&cron).unwrap();
        std::fs::write(cron.join("schedule.yaml"), yaml).unwrap();
        CronStore::load(dir).unwrap()
    }

    #[test]
    fn finished_jobs_counts_only_one_offs_whose_turn_has_ended() {
        let dir = tempfile::tempdir().unwrap();
        let tz = crate::cron::taipei_offset();
        let recent = (chrono::Utc::now() - chrono::Duration::hours(2)).with_timezone(&tz).to_rfc3339();
        let mut store = store_with(
            dir.path(),
            &format!(
                "version: 1\njobs:\n\
                 - id: 1\n  name: once-done\n  schedule: !once_at \"{recent}\"\n  agent: a\n  prompt: p\n  enabled: false\n  fired_at: \"{recent}\"\n\
                 - id: 2\n  name: once-running\n  schedule: !once_at \"{recent}\"\n  agent: a\n  prompt: p\n\
                 - id: 3\n  name: daily-ran\n  schedule: !daily_at \"08:00\"\n  agent: a\n  prompt: p\n\
                 - id: 5\n  name: daily-never\n  schedule: !daily_at \"10:00\"\n  agent: a\n  prompt: p\n\
                 - id: 6\n  name: once-long-ago\n  schedule: !once_at \"2026-10-01T10:00\"\n  agent: a\n  prompt: p\n  enabled: false\n  fired_at: \"2026-10-01T10:00:05+08:00\"\n\
                 - id: 7\n  name: disabled-never-fired\n  schedule: !once_at \"2026-10-02T10:00\"\n  agent: a\n  prompt: p\n  enabled: false\n\
                 - id: 8\n  name: daily-stamped\n  schedule: !daily_at \"11:00\"\n  agent: a\n  prompt: p\n  fired_at: \"{recent}\"\n\
                 - id: 9\n  name: daily-stamped-long-ago\n  schedule: !daily_at \"12:00\"\n  agent: a\n  prompt: p\n  fired_at: \"2026-10-01T12:00:05+08:00\"\n\
                 - id: 10\n  name: list-started\n  schedule: !once_at \"{recent}\"\n  agent: a\n  enabled: false\n  fired_at: \"{recent}\"\n  worklist:\n    file: /tmp/list.json\n\
                 - id: 11\n  name: list-started-long-ago\n  schedule: !once_at \"2026-10-03T10:00\"\n  agent: a\n  enabled: false\n  fired_at: \"2026-10-03T10:00:05+08:00\"\n  worklist:\n    file: /tmp/list.json\n"
            ),
        );
        assert!(store.jobs.iter().all(|j| ![6, 7, 9, 11].contains(&j.id.unwrap())), "超過 7 天的已經搬進歸檔");
        let ran = chrono::Utc::now() - chrono::Duration::hours(1);
        for name in ["once-running", "daily-ran", "daily-stamped"] {
            store.state.last_run.insert(name.into(), ran);
        }
        let done = finished_jobs(&store);
        assert!(done.contains(&1), "一次性的蓋了 fired_at＝回合結束了");
        assert!(done.contains(&6), "歸檔裡觸發過的也算跑完");
        // 回合沒結束前 fired_at 不會有：重啟砍掉的回合有 last_run、沒有
        // fired_at，會被重跑，不算跑完。
        assert!(!done.contains(&2), "一次性的只看 fired_at");
        assert!(!done.contains(&3), "週期性的開始就記 last_run，跑過、沒在飛也不算跑完");
        assert!(!done.contains(&8) && !done.contains(&9), "週期性的就算手改蓋了 fired_at 也不算（歸檔裡的也一樣）");
        assert!(!done.contains(&10) && !done.contains(&11), "工作清單一啟動就蓋 fired_at，清單還在背景跑，不算跑完（歸檔裡的也一樣）");
        assert_eq!(done, [1, 6].into_iter().collect::<HashSet<u32>>(), "停用沒觸發的、沒跑過的都不算");
    }

    #[test]
    fn a_skipped_one_off_is_stamped_fired_but_is_not_finished() {
        let dir = tempfile::tempdir().unwrap();
        let tz = crate::cron::taipei_offset();
        let recent = (chrono::Utc::now() - chrono::Duration::hours(2)).with_timezone(&tz).to_rfc3339();
        let mut store = store_with(
            dir.path(),
            &format!(
                "version: 1\njobs:\n\
                 - id: 1\n  name: ran\n  schedule: !once_at \"{recent}\"\n  agent: a\n  prompt: p\n  enabled: false\n  fired_at: \"{recent}\"\n\
                 - id: 2\n  name: skipped\n  schedule: !once_at \"{recent}\"\n  agent: a\n  prompt: p\n  enabled: false\n  fired_at: \"{recent}\"\n\
                 - id: 3\n  name: skipped-long-ago\n  schedule: !once_at \"2026-10-01T10:00\"\n  agent: a\n  prompt: p\n  enabled: false\n  fired_at: \"2026-10-01T10:00:05+08:00\"\n"
            ),
        );
        assert!(store.jobs.iter().all(|j| j.id != Some(3)), "超過 7 天的已經搬進歸檔");
        assert_eq!(finished_jobs(&store), [1, 2, 3].into_iter().collect::<HashSet<u32>>(), "沒有跳過的紀錄時蓋了 fired_at 就算跑完");
        store.mark_skipped(2).unwrap();
        store.mark_skipped(3).unwrap();
        assert_eq!(finished_jobs(&store), [1].into_iter().collect::<HashSet<u32>>(), "被跳過的（含歸檔裡的）沒有做事，不算跑完");
        let disk = CronStore::load(dir.path()).unwrap();
        assert_eq!(finished_jobs(&disk), [1].into_iter().collect::<HashSet<u32>>(), "重啟後也記得");
    }

    /// 假的 /proc：給定 CPU／記憶體壓力的 avg60 與 MemAvailable（kB）。
    pub(crate) fn fake_proc(dir: &Path, cpu: f64, mem: f64, avail_kb: u64) {
        std::fs::create_dir_all(dir.join("pressure")).unwrap();
        std::fs::write(
            dir.join("pressure/cpu"),
            format!("some avg10=0.00 avg60={cpu:.2} avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("pressure/memory"),
            format!("some avg10=0.00 avg60={mem:.2} avg300=0.00 total=1\nfull avg10=0.00 avg60=99.00 avg300=0.00 total=0\n"),
        )
        .unwrap();
        std::fs::write(dir.join("meminfo"), format!("MemTotal:       16000000 kB\nMemFree:  100 kB\nMemAvailable:   {avail_kb} kB\n")).unwrap();
    }

    #[test]
    fn load_reads_some_avg60_and_mem_available_from_the_given_proc() {
        let dir = tempfile::tempdir().unwrap();
        fake_proc(dir.path(), 12.5, 3.25, 2_000_000);
        let load = Load::read(dir.path(), 1);
        assert_eq!(
            load,
            Load { model_turns: 1, cpu_some_avg60: Some(12.5), memory_some_avg60: Some(3.25), mem_available_kb: Some(2_000_000) },
            "讀 some 那行的 avg60，不是 full"
        );
        assert!(load.over(2).is_empty(), "都在門檻內");
    }

    #[test]
    fn over_names_every_limit_crossed() {
        let busy = Load {
            model_turns: 2,
            cpu_some_avg60: Some(MAX_CPU_SOME_AVG60),
            memory_some_avg60: Some(MAX_MEMORY_SOME_AVG60 + 1.0),
            mem_available_kb: Some(MIN_MEM_AVAILABLE_KB - 1),
        };
        let why = busy.over(2);
        assert_eq!(why.len(), 4, "{why:?}");
        assert!(why[0].contains("排程回合") && why[1].contains("CPU") && why[2].contains("記憶體壓力") && why[3].contains("可用記憶體"), "{why:?}");
        let one = Load { model_turns: 1, ..Default::default() };
        assert!(one.over(2).is_empty(), "差一個才到上限");
        assert_eq!(Load { model_turns: 1, ..Default::default() }.over(1).len(), 1);
    }

    /// The free-memory floor is 1.5 GB, counted in kB. The test above only
    /// compares against the constant itself, so a wrong unit or factor in the
    /// constant would pass it.
    #[test]
    fn the_free_memory_floor_is_one_and_a_half_gigabytes() {
        let at = |mb: u64| Load { mem_available_kb: Some(mb * 1024), ..Default::default() }.over(2);
        assert_eq!(at(1_000).len(), 1, "about 1 GB free is too little");
        assert!(at(1_536).is_empty(), "exactly 1.5 GB is enough");
        assert!(at(2_000).is_empty(), "about 2 GB is enough");
    }

    #[test]
    fn an_unreadable_proc_is_not_counted_as_busy() {
        let dir = tempfile::tempdir().unwrap();
        let load = Load::read(&dir.path().join("nothing-here"), 0);
        assert_eq!(load, Load::default());
        assert!(load.over(2).is_empty(), "量不到不能讓排程永遠不跑");
        std::fs::create_dir_all(dir.path().join("pressure")).unwrap();
        std::fs::write(dir.path().join("pressure/cpu"), "garbage").unwrap();
        assert_eq!(Load::read(dir.path(), 0).cpu_some_avg60, None);
    }

    #[test]
    fn awaitable_job_takes_one_offs_and_refuses_recurring_or_unknown_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_with(
            dir.path(),
            "version: 1\njobs:\n\
             - id: 1\n  name: live\n  schedule: !once_at \"2099-01-01T10:00\"\n  agent: a\n  prompt: p\n\
             - id: 2\n  name: morning\n  schedule: !daily_at \"08:00\"\n  agent: a\n  prompt: p\n\
             - id: 3\n  name: every-hour\n  schedule: !interval_seconds 3600\n  agent: a\n  prompt: p\n\
             - id: 4\n  name: night-list\n  schedule: !once_at \"2099-01-01T00:05\"\n  agent: a\n  worklist:\n    file: /tmp/list.json\n\
             - id: 6\n  name: once-long-ago\n  schedule: !once_at \"2026-10-01T10:00\"\n  agent: a\n  prompt: p\n  enabled: false\n  fired_at: \"2026-10-01T10:00:05+08:00\"\n\
             - id: 7\n  name: disabled-never-fired\n  schedule: !once_at \"2026-10-02T10:00\"\n  agent: a\n  prompt: p\n  enabled: false\n",
        );
        assert_eq!(awaitable_job(&store, 1), Ok(()));
        assert_eq!(awaitable_job(&store, 6), Ok(()), "歸檔裡跑過的可以等（馬上成立）");
        for recurring in [2, 3] {
            let why = awaitable_job(&store, recurring).unwrap_err();
            assert!(why.contains(&format!("job:#{recurring}")) && why.contains("週期性") && why.contains("一次性"), "{why}");
        }
        let why = awaitable_job(&store, 4).unwrap_err();
        assert!(why.contains("job:#4") && why.contains("工作清單") && why.contains("wait=file:"), "{why}");
        for missing in [7, 99] {
            let why = awaitable_job(&store, missing).unwrap_err();
            assert!(why.contains(&format!("job:#{missing}")) && why.contains("找不到"), "歸檔裡停用沒跑的、沒有的號碼都等不到：{why}");
        }
    }

    #[test]
    fn only_one_off_jobs_can_be_deferred() {
        assert!(deferrable(&Schedule::OnceAt("2026-11-01T10:00".into())));
        assert!(!deferrable(&Schedule::DailyAt("08:00".into())));
    }

    #[test]
    fn defer_once_moves_the_one_off_and_writes_it_to_disk_without_touching_last_run() {
        let dir = tempfile::tempdir().unwrap();
        // A fixed fired_at would leave for the archive once it is 7 days old
        // and take the list down to two jobs; keep it recent.
        let tz = crate::cron::taipei_offset();
        let recent = (chrono::Utc::now() - chrono::Duration::hours(2)).with_timezone(&tz).to_rfc3339();
        let mut store = store_with(
            dir.path(),
            &format!(
                "version: 1\njobs:\n\
                 - id: 1\n  name: relay\n  schedule: !once_at \"2026-11-28T22:00\"\n  agent: a\n  prompt: p\n  wait: [\"job:#9\"]\n\
                 - id: 2\n  name: spent\n  schedule: !once_at \"2026-11-28T21:00\"\n  agent: a\n  prompt: p\n  enabled: false\n  fired_at: \"{recent}\"\n\
                 - id: 3\n  name: daily\n  schedule: !daily_at \"08:00\"\n  agent: a\n  prompt: p\n"
            ),
        );
        assert_eq!(store.jobs[0].wait, vec![WaitCond::Job(9)], "schedule.yaml 手寫的 wait 也讀得到");
        let until: chrono::DateTime<chrono::Utc> = "2026-11-28T14:05:00Z".parse().unwrap();
        assert!(store.defer_once("relay", "2026-11-28T22:00", until).unwrap());
        let Schedule::OnceAt(s) = &store.jobs[0].schedule else { panic!("還是一次性的") };
        assert_eq!(crate::cron::parse_once_at(s).unwrap(), until);
        assert!(store.state.last_run.get("relay").is_none(), "沒有觸發就不記 last_run");
        let disk = CronStore::load(dir.path()).unwrap();
        let Schedule::OnceAt(s) = &disk.jobs[0].schedule else { panic!() };
        assert_eq!(crate::cron::parse_once_at(s).unwrap(), until, "要寫回 schedule.yaml，重啟後還是延後的時間");
        assert_eq!(disk.jobs[0].wait, vec![WaitCond::Job(9)], "條件跟著留下");
        assert!(!store.defer_once("spent", "2026-11-28T21:00", until).unwrap(), "跑完的不動");
        assert!(!store.defer_once("daily", "08:00", until).unwrap(), "週期性的不能這樣延");
        assert!(!store.defer_once("gone", "2026-11-28T22:00", until).unwrap());
        assert!(matches!(store.jobs[2].schedule, Schedule::DailyAt(_)), "週期性的沒被改成一次性");
    }

    #[test]
    fn a_job_retimed_by_hand_meanwhile_is_left_at_its_new_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_with(
            dir.path(),
            "version: 1\njobs:\n- id: 1\n  name: relay\n  schedule: !once_at \"2026-11-28T22:00\"\n  agent: a\n  prompt: p\n",
        );
        let retimed = "version: 1\njobs:\n- id: 1\n  name: relay\n  schedule: !once_at \"2099-01-02T09:00\"\n  agent: a\n  prompt: p2\n";
        let file = dir.path().join("cron").join("schedule.yaml");
        std::fs::write(&file, retimed).unwrap();
        let until: chrono::DateTime<chrono::Utc> = "2026-11-28T14:05:00Z".parse().unwrap();
        assert!(!store.defer_once("relay", "2026-11-28T22:00", until).unwrap(), "檢查時看到的時間已經被改掉，不動");
        let Schedule::OnceAt(s) = &store.jobs[0].schedule else { panic!() };
        assert_eq!(s, "2099-01-02T09:00", "操作者改的時間留著");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), retimed, "檔案也不動");
        // 同一個時間點換個寫法不算改過。
        assert!(store.defer_once("relay", "2099-01-02T09:00:00+08:00", until).unwrap());
    }

    #[test]
    fn a_broken_hand_edit_is_not_overwritten_when_a_waiting_job_is_moved() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_with(
            dir.path(),
            "version: 1\njobs:\n- id: 1\n  name: relay\n  schedule: !once_at \"2026-11-28T22:00\"\n  agent: a\n  prompt: p\n",
        );
        let half_typed = "version: 1\njobs:\n- id: 1\n  name: relay\n  schedule: [\n";
        let file = dir.path().join("cron").join("schedule.yaml");
        std::fs::write(&file, half_typed).unwrap();
        let until: chrono::DateTime<chrono::Utc> = "2026-11-28T14:05:00Z".parse().unwrap();
        assert!(store.defer_once("relay", "2026-11-28T22:00", until).unwrap(), "記憶體裡照樣延，迴圈不會一直重抓");
        let Schedule::OnceAt(s) = &store.jobs[0].schedule else { panic!() };
        assert_eq!(crate::cron::parse_once_at(s).unwrap(), until);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            half_typed,
            "讀不懂的手改檔不能被舊清單蓋掉"
        );
    }
}
