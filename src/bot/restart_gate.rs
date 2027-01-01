
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, FixedOffset, Utc};
use serde::{Deserialize, Serialize};
use teloxide::types::{CallbackQuery, Message};
use tracing::warn;

/// `<data_dir>` 底下放這些檔案的資料夾。
pub const DIR_REL: &str = "restart";
const STATE_FILE: &str = "state.json";
const HELD_FILE: &str = "held.jsonl";
const REPLAY_FILE: &str = "held.replaying.jsonl";
/// 重放副本裡已經處理完的（一行一個 key）。副本要留到交出去的每一則都處理完才刪
/// （審查第 2 輪 ②）；中途當掉，下次開機靠這份跳過做完的，不重複處理。
const REPLAY_DONE_FILE: &str = "held.replayed.jsonl";
const HISTORY_FILE: &str = "restarts.jsonl";
/// kage 開機時寫下自己的 PID。部署腳本看到它等於 systemd 的 MainPID，才知道
/// 現在跑的這一版會接手重啟；舊版不寫，腳本就照舊直接重啟。
const HANDOFF_PID_FILE: &str = "handoff.pid";
/// 部署腳本編完（或失敗）留下的結果；kage 改名成 `build.taken` 表示接手。
/// 格式與流程見 `scripts/lib/deploy-handoff.sh`。
const BUILD_DONE_FILE: &str = "build.done";
const BUILD_TAKEN_FILE: &str = "build.taken";
/// 被重啟延後、重啟後觸發時要說一聲「補跑」的排程（跨過重啟，所以落檔）。
const CATCHUP_FILE: &str = "catchup.jsonl";
/// 真的補跑了哪些：哪一次重啟延後的、原定幾點、實際幾點跑。
const CATCHUP_LOG_FILE: &str = "catchups.jsonl";
/// 補跑名單裡放超過這麼久還沒觸發（排程被刪了之類）就清掉。
const CATCHUP_KEEP_SECS: i64 = 48 * 3600;
/// 觸發時比原定晚這麼多才算「補跑」；重啟比預估早結束、準時跑到的不說。
const CATCHUP_LATE_SECS: i64 = 60;

/// 沒有紀錄可估時，預抓窗口先抓這麼長（自訂：過去部署含重啟約 5–7 分鐘，
/// 單純重啟一兩分鐘）。
pub const FIRST_GUESS_DEPLOY_SECS: i64 = 10 * 60;
pub const FIRST_GUESS_RESTART_SECS: i64 = 2 * 60;
/// 預抓窗口在預估恢復時間之後再多看這麼久（自訂）。
pub const LOOKAHEAD_BUFFER_SECS: i64 = 5 * 60;

/// 等待清單裡放超過這麼久的，重放時要照實說明（不默默丟掉）。
pub const STALE_AFTER_SECS: i64 = 24 * 3600;

pub const ESTIMATE_WINDOW: usize = 5;

/// 這次是哪一種。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartKind {
    /// `/restart`：同一個執行檔重新啟動。
    Restart,
    /// `/deploy`：先編譯新版，編好才重啟。
    Deploy,
}

impl RestartKind {
    /// 通知裡的動詞。
    pub fn label(self) -> &'static str {
        match self {
            RestartKind::Restart => "重啟",
            RestartKind::Deploy => "重新建置",
        }
    }

    fn slug(self) -> &'static str {
        match self {
            RestartKind::Restart => "restart",
            RestartKind::Deploy => "deploy",
        }
    }
}

/// 一次重啟經過的階段，照時間先後。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// 有人下了指令；從這一刻起不再開新回合。
    Requested,
    /// `/deploy`：開始編譯。
    BuildStarted,
    /// `/deploy`：編譯完成。
    BuildDone,
    /// 在跑的回合都做完了。
    Drained,
    /// 舊行程即將結束。
    Stopping,
    /// 新行程起來了。
    Started,
    /// 等待清單都交出去了，恢復正常。
    Replayed,
    /// 這次沒有重啟（例如編譯失敗），直接恢復正常。
    Cancelled,
}

/// 某個階段發生的時間。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseMark {
    pub phase: Phase,
    pub at: DateTime<Utc>,
}

/// 貼在某個 agent 話題的那則通知；重啟後要改成「已重啟完畢」。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub chat_id: i64,
    pub thread_id: i64,
    pub message_id: i32,
}

/// 一次重啟／重新建置的完整紀錄。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestartRecord {
    /// `restart-20261129T101500Z` 這種形式；同一秒不會有第二次（閘門一次只允許一個）。
    pub id: String,
    pub kind: RestartKind,
    /// 下指令的人的角色（例如 owner）。
    pub requested_by: String,
    pub phases: Vec<PhaseMark>,
    /// 等了哪些回合（agent 名）。
    #[serde(default)]
    pub waited_for: Vec<String>,
    /// 停機前等待清單有幾則。
    #[serde(default)]
    pub held: usize,
    /// 因為這次而延後的排程：一開始預抓到窗口內會到點的，加上期間真的到點被擋下的。
    /// 重啟後實際補跑記在 `catchups.jsonl`。
    #[serde(default)]
    pub deferred_jobs: Vec<DeferredJob>,
    /// 要在重啟後改寫的通知。
    #[serde(default)]
    pub notices: Vec<Notice>,
    #[serde(default)]
    pub errors: Vec<String>,
    /// 下指令的那則訊息（回覆進度用）。編譯途中 kage 自己重啟時，開機靠它接回建置
    /// 監看、回覆到同一個地方（審查第 2 輪 ⑦）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_in: Option<Message>,
}

impl RestartRecord {
    pub fn new(kind: RestartKind, requested_by: &str, now: DateTime<Utc>) -> Self {
        Self {
            id: format!("{}-{}", kind.slug(), now.format("%Y%m%dT%H%M%SZ")),
            kind,
            requested_by: requested_by.to_string(),
            phases: vec![PhaseMark { phase: Phase::Requested, at: now }],
            waited_for: Vec::new(),
            held: 0,
            deferred_jobs: Vec::new(),
            notices: Vec::new(),
            errors: Vec::new(),
            asked_in: None,
        }
    }

    /// 記下某個階段的時間。同一階段只記第一次——重送的訊號不能把時間往後推。
    pub fn mark(&mut self, phase: Phase, at: DateTime<Utc>) {
        if self.at(phase).is_none() {
            self.phases.push(PhaseMark { phase, at });
        }
    }

    pub fn at(&self, phase: Phase) -> Option<DateTime<Utc>> {
        self.phases.iter().find(|m| m.phase == phase).map(|m| m.at)
    }

    pub fn requested_at(&self) -> DateTime<Utc> {
        self.at(Phase::Requested)
            .unwrap_or_else(|| self.phases.first().map(|m| m.at).unwrap_or_default())
    }

    /// 編譯花了幾秒（只有重新建置有）。
    pub fn build_secs(&self) -> Option<i64> {
        Some((self.at(Phase::BuildDone)? - self.at(Phase::BuildStarted)?).num_seconds())
    }

    /// 停機幾秒：舊行程結束到新行程起來。
    pub fn down_secs(&self) -> Option<i64> {
        Some((self.at(Phase::Started)? - self.at(Phase::Stopping)?).num_seconds())
    }

    /// 等回合做完花了幾秒（重新建置從編好開始算）。
    pub fn drain_secs(&self) -> Option<i64> {
        let from = self.at(Phase::BuildDone).unwrap_or_else(|| self.requested_at());
        Some((self.at(Phase::Drained)? - from).num_seconds())
    }

    /// 這一次已經結束（清單拿空開門了，或取消了）、寫過歷史；只是重放出去的還沒
    /// 全部處理完，紀錄暫時留在 state.json。開機讀到這種：只把沒做完的接著重放，
    /// 不再改通知、不再寫一次歷史。
    pub fn is_finished(&self) -> bool {
        self.at(Phase::Replayed).is_some() || self.at(Phase::Cancelled).is_some()
    }

    /// `/deploy` 還在編譯（開始了、還沒編好、也沒取消）。這時 kage 自己重啟（當掉被
    /// 拉起），部署腳本其實還在編：開機不能報「已重新建置完畢」，要接回建置監看
    /// （審查第 2 輪 ⑦）。
    pub fn is_building(&self) -> bool {
        self.kind == RestartKind::Deploy
            && self.at(Phase::BuildStarted).is_some()
            && self.at(Phase::BuildDone).is_none()
            && !self.is_finished()
    }
}

/// 因為重啟而延後的一個排程。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeferredJob {
    pub name: String,
    pub agent: String,
    /// 原定什麼時候跑。
    pub due_at: DateTime<Utc>,
}

/// 補跑名單的一筆：哪一次重啟延後的哪個排程。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatchUp {
    pub restart_id: String,
    pub kind: RestartKind,
    pub job: DeferredJob,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CatchUpFired {
    restart_id: String,
    name: String,
    agent: String,
    due_at: DateTime<Utc>,
    fired_at: DateTime<Utc>,
}

/// 部署腳本留下的建置結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildSignal {
    /// 對應哪一次 `/deploy`（紀錄的 id，kage 寫進 deploy.env 交給腳本）。
    pub id: String,
    pub ok: bool,
    /// 編好的 commit（失敗時空白）。
    pub rev: String,
    /// 失敗原因（成功時空白）。
    pub reason: String,
}

/// `key=value` 一行一個；缺 id 或 status 不認得就當沒收到（不猜）。
pub fn parse_build_signal(text: &str) -> Option<BuildSignal> {
    let (mut id, mut status, mut rev, mut reason) = (None, None, String::new(), String::new());
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim().to_string();
        match k.trim() {
            "id" => id = Some(v),
            "status" => status = Some(v),
            "rev" => rev = v,
            "reason" => reason = v,
            _ => {}
        }
    }
    let ok = match status?.as_str() {
        "ok" => true,
        "failed" => false,
        _ => return None,
    };
    let id = id.filter(|s| !s.is_empty())?;
    Some(BuildSignal { id, ok, rev, reason })
}

/// 預抓窗口的終點：現在＋預估要多久＋緩衝。沒有紀錄可估就用第一次的猜測值。
pub fn lookahead_until(kind: RestartKind, est: Option<Estimate>, now: DateTime<Utc>) -> DateTime<Utc> {
    let secs = match est {
        Some(e) => e.total_secs(),
        None => match kind {
            RestartKind::Deploy => FIRST_GUESS_DEPLOY_SECS,
            RestartKind::Restart => FIRST_GUESS_RESTART_SECS,
        },
    };
    now + chrono::Duration::seconds(secs + LOOKAHEAD_BUFFER_SECS)
}

/// 這次大概要多久：最近幾次的中位數。不含「等目前的回合做完」——那段取決於
/// 手上在跑什麼，用過去的數字猜只會更不準。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Estimate {
    /// 編譯幾秒；`/restart` 是 0。
    pub build_secs: i64,
    /// 停機幾秒。
    pub down_secs: i64,
    /// 停機那一項用了幾筆紀錄。
    pub samples: usize,
}

impl Estimate {
    pub fn total_secs(&self) -> i64 {
        self.build_secs + self.down_secs
    }
}

fn median(mut v: Vec<i64>) -> Option<i64> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    let n = v.len();
    Some(if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2 })
}

/// 用 `history`（檔案順序＝時間順序）估這次要多久。停機時間兩種都一樣，
/// 所以兩種的紀錄都拿來算；編譯時間只看重新建置。沒有足夠紀錄就回 `None`
/// ——通知會照實寫「還沒有估計」，不編一個數字。
pub fn estimate(history: &[RestartRecord], kind: RestartKind) -> Option<Estimate> {
    let downs: Vec<i64> = history
        .iter()
        .rev()
        .filter_map(RestartRecord::down_secs)
        .filter(|s| *s >= 0)
        .take(ESTIMATE_WINDOW)
        .collect();
    let samples = downs.len();
    let down_secs = median(downs)?;
    let build_secs = match kind {
        RestartKind::Restart => 0,
        RestartKind::Deploy => median(
            history
                .iter()
                .rev()
                .filter(|r| r.kind == RestartKind::Deploy)
                .filter_map(RestartRecord::build_secs)
                .filter(|s| *s >= 0)
                .take(ESTIMATE_WINDOW)
                .collect(),
        )?,
    };
    Some(Estimate { build_secs, down_secs, samples })
}

/// 等待清單裡的一筆：原封不動的 Telegram 更新，重啟後照原本的流程處理。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeldUpdate {
    Message(Message),
    EditedMessage(Message),
    Callback(CallbackQuery),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeldEntry {
    pub held_at: DateTime<Utc>,
    pub update: HeldUpdate,
}

/// 一則訊息在等待清單裡的 key（[`HeldEntry::key`] 的訊息版）。相簿的延遲派送用它
/// 把整組照片記成「做完」（見 [`RestartGate::adopt_replay`]）。
pub fn message_key(m: &Message) -> String {
    format!("m:{}:{}", m.chat.id.0, m.id.0)
}

impl HeldEntry {
    /// 去重用：Telegram 在重啟後可能把最後一批還沒確認的更新再送一次。
    pub fn key(&self) -> String {
        match &self.update {
            HeldUpdate::Message(m) => message_key(m),
            HeldUpdate::EditedMessage(m) => format!(
                "e:{}:{}:{}",
                m.chat.id.0,
                m.id.0,
                m.edit_date().map(|d| d.timestamp()).unwrap_or_default()
            ),
            HeldUpdate::Callback(q) => format!("c:{}", q.id),
        }
    }

    /// 放超過 [`STALE_AFTER_SECS`] 的要照實說明。
    pub fn is_stale(&self, now: DateTime<Utc>) -> bool {
        (now - self.held_at).num_seconds() > STALE_AFTER_SECS
    }

    /// 要在哪裡說明「這則排隊很久了」：（聊天室, 話題, 回覆哪一則）。
    /// 按鈕的話是按鈕所在那則訊息；拿不到所在訊息（太舊的按鈕）就沒地方說。
    pub fn reply_target(&self) -> Option<(i64, Option<i32>, i32)> {
        let m = match &self.update {
            HeldUpdate::Message(m) | HeldUpdate::EditedMessage(m) => m,
            HeldUpdate::Callback(q) => q.message.as_ref()?,
        };
        Some((m.chat.id.0, m.thread_id, m.id.0))
    }
}

/// 審查第 2 輪 ⑤：同一則訊息在清單裡的編輯，併進原訊息（留在原訊息的位置、用
/// 編輯後的內容），不另外重放——重放只保證開 task 的順序，帶附件的原訊息在路上
/// 卡一下，編輯就可能先跑、找不到原訊息而落空，最後處理的是改之前的內容。
/// 清單裡沒有原訊息的編輯（原訊息門關前就處理了）照舊留著，走編輯的流程。
/// 第二個值：每則原訊息吸收了哪些編輯的 key（原訊息做完時一起記成做完）。
pub fn fold_edits(entries: Vec<HeldEntry>) -> (Vec<HeldEntry>, HashMap<String, Vec<String>>) {
    let mut out: Vec<HeldEntry> = Vec::with_capacity(entries.len());
    let mut at: HashMap<(i64, i32), usize> = HashMap::new();
    let mut absorbed: HashMap<String, Vec<String>> = HashMap::new();
    for e in entries {
        match &e.update {
            HeldUpdate::Message(m) => {
                at.insert((m.chat.id.0, m.id.0), out.len());
                out.push(e);
            }
            HeldUpdate::EditedMessage(m) => match at.get(&(m.chat.id.0, m.id.0)) {
                Some(&i) => {
                    absorbed.entry(out[i].key()).or_default().push(e.key());
                    out[i].update = HeldUpdate::Message(m.clone());
                }
                None => out.push(e),
            },
            HeldUpdate::Callback(_) => out.push(e),
        }
    }
    (out, absorbed)
}

/// 重放的編輯等原訊息時多久看一次、最多等多久（自訂：附件下載通常幾秒；等不到就
/// 照舊交出去，不讓一則編輯一直卡著）。見 [`RestartGate::wait_for_replayed_original`]。
pub const EDIT_POLL: std::time::Duration = std::time::Duration::from_millis(200);
pub const EDIT_WAITS_FOR_ORIGINAL: std::time::Duration = std::time::Duration::from_secs(120);

pub fn message_passes(text: &str) -> bool {
    crate::bot::admin::parse_restart_command(text)
        || crate::bot::admin::parse_deploy_command(text)
        || crate::bot::admin::parse_joblist_command(text)
}

/// 準備重啟期間照常處理的按鈕：在跑的回合要用到的（核准、延長／中斷本輪），
/// 和重啟／部署的控制鈕。擋下它們，在跑的回合就等不到答案、永遠做不完。
/// 其他按鈕（多半會開新回合）先排隊。
pub fn callback_passes(data: &str) -> bool {
    // The immediate-run handler checks the restart gate before launching.
    data.starts_with("turn:")
        || data.starts_with("appr:")
        || data.starts_with("rst_")
        || data == "dep_force"
        || crate::bot::admin::JobRunNowCallback::from_data(data).is_some()
}

pub fn callback_refused(data: &str) -> Option<&'static str> {
    if data.starts_with("xfer:") {
        return Some(XFER_REFUSED_TOAST);
    }
    if data.starts_with("panel:") {
        return Some(MENU_REFUSED_TOAST);
    }
    crate::bot::menu::MenuCallback::from_data(data).map(|_| MENU_REFUSED_TOAST)
}

/// 這則更新交給處理流程後，要不要登記成「還在處理」（見 [`RestartGate::start_work`]）。
/// `/restart`、`/deploy` 本身不算：重啟就是它們發起的，算進去就會等到自己。
pub fn update_counts_as_work(text: Option<&str>) -> bool {
    !text.is_some_and(|t| crate::bot::admin::parse_restart_command(t) || crate::bot::admin::parse_deploy_command(t))
}

/// 門關之前已經收進來、還沒做完的事（審查第 1 輪 ③⑥）。排空除了等已登記的回合，
/// 也要等這些：已經交給處理流程、還沒登記成回合的更新（還在等路由、狀態通知、
/// 話題鎖），和背景工作清單正在做的那一項（派工或驗證）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work {
    /// 入口（或重放）交給處理流程的一則訊息、編輯或按鈕。
    Update,
    /// 工作清單正在做的一項；值＝排程名稱。
    Worklist(String),
}

/// 登記一件「還在處理」的事；丟掉就移除。提早 return、`?`、panic 都會丟掉它，
/// 不會留下一筆永遠做不完、擋住重啟的登記。
pub struct WorkGuard {
    inner: Arc<Inner>,
    id: u64,
    /// 重放的那一則（[`RestartGate::start_replay`]）：處理流程回來後呼叫
    /// [`WorkGuard::handled`] 才記成「做完」。
    done_key: Option<String>,
}

impl WorkGuard {
    /// 重放的這一則處理完了（處理流程已經回來）：先記成「做完」，再撤掉登記——
    /// 先撤登記的話，排空可能在「做完」落檔前就通過，重啟後又處理一次。
    ///
    /// 「做完」只在這裡記（Review ①）：任務被取消（關機時 runtime 丟掉
    /// 還在等話題鎖的任務）或 panic，guard 只是被丟掉，不算做完，下次開機照樣
    /// 交出去。跟回合紀錄（`InflightTicket::complete`）同一個取捨：寧可再處理
    /// 一次，也不要漏掉。
    pub fn handled(mut self) {
        if let Some(key) = self.done_key.take() {
            // 兩把鎖不巢狀：這裡只碰 state 的鎖，work 的鎖等 Drop 再碰。
            RestartGate { inner: self.inner.clone() }.replay_handled(&key);
        }
    }
}

impl Drop for WorkGuard {
    fn drop(&mut self) {
        self.inner.work.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.id);
        if let Some(key) = &self.done_key {
            warn!(
                target: "kage::restart",
                key = %key,
                "a replayed update was dropped before its handler returned — it stays on the list for the next boot"
            );
        }
    }
}

/// 「還在等誰」裡列得出名字的工作：工作清單（名字＋做了幾分鐘）。
pub fn worklists_in_progress(work: &[(Work, DateTime<Utc>)], now: DateTime<Utc>) -> Vec<(String, u64)> {
    work.iter()
        .filter_map(|(w, since)| match w {
            Work::Worklist(name) => Some((format!("工作清單「{name}」"), (now - *since).num_minutes().max(0) as u64)),
            Work::Update => None,
        })
        .collect()
}

/// 這則 `/restart`（`sent_at`＝Telegram 標的送出時間）是不是已經處理過的那一則。
/// 重啟前最後一批更新若沒被確認，Telegram 會在開機後再送一次；把它當成新指令
/// 就會一直重啟下去。送出時間不晚於上一次「收到指令」的時間＝同一則。
pub fn already_handled(history: &[RestartRecord], sent_at: DateTime<Utc>) -> bool {
    history.last().is_some_and(|last| sent_at <= last.requested_at())
}

/// 已經有一次在進行中。
#[derive(Debug, Clone, PartialEq)]
pub enum BeginError {
    AlreadyInProgress(Box<RestartRecord>),
    Io(String),
}

#[derive(Debug, Clone)]
pub struct Resumed {
    pub record: RestartRecord,
    pub held: Vec<HeldEntry>,
    /// 上一個行程是在編譯途中重啟的（見 [`RestartRecord::is_building`]）：門開著，
    /// 開機要接回建置監看，不是重放完就結束。
    pub building: bool,
}

struct Inner {
    dir: PathBuf,
    holding: AtomicBool,
    /// 進行中的紀錄＋所有檔案動作都在這把鎖裡。
    state: Mutex<GateState>,
    /// 還在處理的事（見 [`Work`]）；跟檔案無關，另用一把鎖，丟 guard 不必等寫檔。
    work: Mutex<HashMap<u64, (Work, DateTime<Utc>)>>,
    next_work: AtomicU64,
    /// Review ②：每則原訊息最新一次編輯的號碼（見 [`RestartGate::edit_ticket`]）。
    edit_tickets: Mutex<HashMap<String, u64>>,
    next_edit: AtomicU64,
}

#[derive(Default)]
struct GateState {
    current: Option<RestartRecord>,
    /// 這次重放過的 key（去重）。
    replayed: HashSet<String>,
    /// 已經交給重放、還沒處理完的 key（審查第 2 輪 ②）。交出去的當下就記（不等
    /// spawn），清空前重放副本不刪。
    pending: HashSet<String>,
    /// 其中由相簿延遲派送負責記「做完」的（照片先進記憶體緩衝，handler 返回時
    /// 還沒派送）。
    adopted: HashSet<String>,
    /// 原訊息 key → 併進它的編輯 key（見 [`fold_edits`]）；原訊息做完時一起記。
    absorbed: HashMap<String, Vec<String>>,
    /// 已經記成做完的 key（開機讀回的＋這個行程記的），清檔時一起清。等待清單寫不進
    /// 副本時，交出去的那幾則會留在 `held.jsonl`；之後再從那裡拿，不能再交一次
    /// （Review ②）。
    done: HashSet<String>,
}

/// 行程內共用的閘門；clone 只是多一個 `Arc`。
#[derive(Clone)]
pub struct RestartGate {
    inner: Arc<Inner>,
}

impl RestartGate {
    /// 不讀任何檔案、門是開的。開機要接續上一次時呼叫 [`RestartGate::resume_after_boot`]。
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            inner: Arc::new(Inner {
                dir: dir.into(),
                holding: AtomicBool::new(false),
                state: Mutex::new(GateState::default()),
                work: Mutex::new(HashMap::new()),
                next_work: AtomicU64::new(1),
                edit_tickets: Mutex::new(HashMap::new()),
                next_edit: AtomicU64::new(1),
            }),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    /// 現在是不是在排隊（準備重啟中，或重啟後還在重放清單）。
    pub fn is_holding(&self) -> bool {
        self.inner.holding.load(Ordering::SeqCst)
    }

    /// 登記一件還在處理的事，直到回傳的 guard 被丟掉。入口要在看門**之前**登記：
    /// 門若剛好在兩者之間關上，排空判定也看得到它。
    pub fn start_work(&self, what: Work, now: DateTime<Utc>) -> WorkGuard {
        let id = self.inner.next_work.fetch_add(1, Ordering::SeqCst);
        self.inner.work.lock().unwrap_or_else(|p| p.into_inner()).insert(id, (what, now));
        WorkGuard { inner: self.inner.clone(), id, done_key: None }
    }

    /// 重放一則等待清單裡的更新：跟 [`RestartGate::start_work`] 一樣登記成還在處理；
    /// 處理流程回來後呼叫 [`WorkGuard::handled`] 才記成「做完」——重放副本要等交出去
    /// 的每一則都做完才刪（審查第 2 輪 ②）。
    pub fn start_replay(&self, entry: &HeldEntry, now: DateTime<Utc>) -> WorkGuard {
        let mut guard = self.start_work(Work::Update, now);
        guard.done_key = Some(entry.key());
        guard
    }

    /// 相簿分支：這張照片如果是重放出來的，「做完」改由延遲派送記（handler 返回時
    /// 照片還在記憶體緩衝裡，這時記做完，當掉就找不回來）。不是重放的就什麼都不做。
    pub fn adopt_replay(&self, msg: &Message) {
        let key = message_key(msg);
        let mut st = self.lock();
        if st.pending.contains(&key) {
            st.adopted.insert(key);
        }
    }

    /// Review ③：這則編輯的原訊息也是重放出來、還沒處理完的（例如帶附件、
    /// 還在下載）。
    pub fn original_still_replaying(&self, edited: &Message) -> bool {
        self.lock().pending.contains(&message_key(edited))
    }

    /// Review ②：一則編輯（平常入口或重放，交給任務之前）先領號碼。同一則
    /// 原訊息被改了好幾次、各自在等原訊息時，醒來的順序不一定照收到的順序；Telegram
    /// 每次編輯都帶整段新文字，所以只套最新那次——舊的晚醒就整則略過，不會蓋掉新的。
    pub fn edit_ticket(&self, edited: &Message) -> u64 {
        let n = self.inner.next_edit.fetch_add(1, Ordering::SeqCst);
        self.edits().insert(message_key(edited), n);
        n
    }

    /// 這個號碼是不是這則原訊息最新的一次編輯。要在套用的同一把鎖裡問，問完到套上
    /// 之間才不會有別的編輯擠進來。
    pub fn is_latest_edit(&self, edited: &Message, ticket: u64) -> bool {
        self.edits().get(&message_key(edited)) == Some(&ticket)
    }

    /// 這次編輯處理完了（套上、落空、略過都算）：是最新那次就把號碼清掉，表不會越長
    /// 越大。比它舊的之後才醒來，查不到號碼一樣不是最新、照樣略過。
    pub fn edit_settled(&self, edited: &Message, ticket: u64) {
        let key = message_key(edited);
        let mut edits = self.edits();
        if edits.get(&key) == Some(&ticket) {
            edits.remove(&key);
        }
    }

    fn edits(&self) -> std::sync::MutexGuard<'_, HashMap<String, u64>> {
        self.inner.edit_tickets.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 相簿延遲派送做完：把這一組裡重放出來的照片記成做完。
    pub fn replay_done(&self, keys: &[String]) {
        let mut st = self.lock();
        for key in keys {
            st.adopted.remove(key);
            self.mark_done(&mut st, key);
        }
    }

    /// 重放的處理流程回來時呼叫（[`WorkGuard::handled`]）：相簿照片等延遲派送記，
    /// 其他的現在記。
    fn replay_handled(&self, key: &str) {
        let mut st = self.lock();
        if st.adopted.contains(key) {
            return;
        }
        self.mark_done(&mut st, key);
    }

    fn mark_done(&self, st: &mut GateState, key: &str) {
        if !st.pending.remove(key) {
            return;
        }
        let edits = st.absorbed.remove(key).unwrap_or_default();
        for k in std::iter::once(key).chain(edits.iter().map(String::as_str)) {
            if let Err(e) = self.append_line(REPLAY_DONE_FILE, &k) {
                warn!(target: "kage::restart", "noting a replayed update as handled failed: {e}");
            }
            st.done.insert(k.to_string());
        }
        if !self.is_holding() {
            self.settle(st);
        }
    }

    /// 門開著、沒有進行中的這一次：交出去的都做完了就清掉重放副本和 state.json；
    /// 還有沒做完的就先留著（開機時接著重放）。
    ///
    /// 等待清單也在這裡清（Review ②）：門開著不會再有新的排進來，裡面剩的
    /// 只會是寫不進副本、已經交出去（也都做完了）的那幾則。做完清單跟著清掉後還留著
    /// 它們，下一次重啟會再交一次。
    fn settle(&self, st: &mut GateState) {
        if !st.pending.is_empty() {
            return;
        }
        // 先刪等待清單、再刪重放副本、最後才刪做完清單（Review ）：刪到一半當掉，
        // 留下來的每一則都還查得到「做完了」，開機不會再交一次。反過來先刪做完清單，
        // 留下的等待清單開機會整份重交。
        // Review P2：前兩個檔有一個刪不掉（暫時的讀寫錯誤），做完清單就留著——
        // 殘留的副本下次開機會再讀進來，靠它才知道裡面的都做完了、不再交一次。
        let mut copies_gone = true;
        for f in [HELD_FILE, REPLAY_FILE] {
            if let Err(e) = std::fs::remove_file(self.inner.dir.join(f)) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    warn!(target: "kage::restart", "removing {f} failed — keeping the done list: {e}");
                    copies_gone = false;
                }
            }
        }
        if copies_gone {
            let _ = std::fs::remove_file(self.inner.dir.join(REPLAY_DONE_FILE));
            st.done.clear();
        }
        st.adopted.clear();
        st.absorbed.clear();
        // 新的一次已經開始的話，state.json 是它的，不能刪。
        if st.current.is_none() {
            if let Err(e) = self.write_state(None) {
                warn!(target: "kage::restart", "clearing restart state failed: {e}");
            }
        }
    }

    /// 現在還在處理的事，先開始的在前。
    pub fn work(&self) -> Vec<(Work, DateTime<Utc>)> {
        let map = self.inner.work.lock().unwrap_or_else(|p| p.into_inner());
        let mut v: Vec<(u64, (Work, DateTime<Utc>))> = map.iter().map(|(k, v)| (*k, v.clone())).collect();
        v.sort_by_key(|(k, _)| *k);
        v.into_iter().map(|(_, w)| w).collect()
    }

    /// 已經交給處理流程、還沒做完的更新有幾則（還沒變成回合的也算）。
    pub fn updates_in_progress(&self) -> usize {
        self.inner.work.lock().unwrap_or_else(|p| p.into_inner()).values().filter(|(w, _)| *w == Work::Update).count()
    }

    pub fn current(&self) -> Option<RestartRecord> {
        self.lock().current.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        // 鎖中毒＝某次寫檔 panic；狀態本身仍可用，不能讓整個閘門跟著壞掉。
        self.inner.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 開始準備：關門、寫下這次的紀錄。已經有一次在進行中就不重來。
    pub fn begin(
        &self,
        kind: RestartKind,
        requested_by: &str,
        now: DateTime<Utc>,
    ) -> Result<RestartRecord, BeginError> {
        self.start(kind, requested_by, now, true)
    }

    /// `/deploy`：開始編譯。紀錄先寫好（之後的 `/restart`、`/deploy` 知道已經在
    /// 進行、排程先不開新回合），但**門不關**——編譯期間訊息照常處理，編好才
    /// [`RestartGate::close_door`]。
    pub fn begin_build(&self, requested_by: &str, now: DateTime<Utc>) -> Result<RestartRecord, BeginError> {
        self.start(RestartKind::Deploy, requested_by, now, false)
    }

    fn start(
        &self,
        kind: RestartKind,
        requested_by: &str,
        now: DateTime<Utc>,
        close: bool,
    ) -> Result<RestartRecord, BeginError> {
        let mut st = self.lock();
        if let Some(cur) = &st.current {
            return Err(BeginError::AlreadyInProgress(Box::new(cur.clone())));
        }
        let mut rec = RestartRecord::new(kind, requested_by, now);
        if !close {
            rec.mark(Phase::BuildStarted, now);
        }
        self.write_state(Some(&rec)).map_err(|e| BeginError::Io(e.to_string()))?;
        st.current = Some(rec.clone());
        st.replayed.clear();
        if close {
            self.inner.holding.store(true, Ordering::SeqCst);
        }
        Ok(rec)
    }

    /// 編好了：記下時間、關門，從現在起訊息與按鈕排隊。
    pub fn close_door(&self, now: DateTime<Utc>) -> Option<RestartRecord> {
        let mut st = self.lock();
        let rec = st.current.as_mut()?;
        rec.mark(Phase::BuildDone, now);
        let snapshot = rec.clone();
        if let Err(e) = self.write_state(Some(&snapshot)) {
            warn!(target: "kage::restart", "writing restart state failed: {e}");
        }
        self.inner.holding.store(true, Ordering::SeqCst);
        Some(snapshot)
    }

    /// 有一次重啟／重新建置在進行（含編譯中、門還開著的那段，和重啟後重放清單
    /// 的那段）。排程看這個：編譯期間到點的也延到重啟後，免得剛開的長回合拖住重啟。
    pub fn in_progress(&self) -> bool {
        self.lock().current.is_some()
    }

    // ── 部署腳本交接 ──────────────────────────────────────────────────────

    /// 開機時寫下自己的 PID（見 [`HANDOFF_PID_FILE`]）。
    pub fn write_handoff_pid(&self, pid: u32) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.inner.dir)?;
        std::fs::write(self.inner.dir.join(HANDOFF_PID_FILE), format!("{pid}\n"))
    }

    /// 開始新的一次部署前，清掉上一次留下、沒人拿走的建置結果。
    pub fn clear_build_signal(&self) {
        for f in [BUILD_DONE_FILE, BUILD_TAKEN_FILE] {
            let _ = std::fs::remove_file(self.inner.dir.join(f));
        }
    }

    /// 拿部署腳本的建置結果。先把 `build.done` 改名成 `build.taken` 再讀：腳本
    /// 看到檔案不見了才知道 kage 接手；改名是原子的，腳本逾時自己收回時，兩邊
    /// 不會都以為是自己的。`id` 不是這一次的（上一次留下的）不算。
    pub fn take_build_signal(&self, expected_id: &str) -> Option<BuildSignal> {
        let taken = self.inner.dir.join(BUILD_TAKEN_FILE);
        std::fs::rename(self.inner.dir.join(BUILD_DONE_FILE), &taken).ok()?;
        let text = std::fs::read_to_string(&taken).ok()?;
        let Some(sig) = parse_build_signal(&text) else {
            warn!(target: "kage::restart", "unreadable build result — ignoring it");
            return None;
        };
        if sig.id != expected_id {
            warn!(target: "kage::restart", got = %sig.id, want = expected_id, "a build result for another deploy — ignoring it");
            return None;
        }
        Some(sig)
    }

    /// 開機接回建置監看時用（Review ⑤）：上一個行程可能已經把結果改名成
    /// `build.taken`、還沒記下「編好了」就當掉——部署腳本看到被領走就結束了，不會
    /// 再寫一次。讀那一份、不改名；`id` 不是這一次的不算。
    pub fn taken_build_signal(&self, expected_id: &str) -> Option<BuildSignal> {
        let text = std::fs::read_to_string(self.inner.dir.join(BUILD_TAKEN_FILE)).ok()?;
        let sig = parse_build_signal(&text)?;
        (sig.id == expected_id).then_some(sig)
    }

    // ── 被延後的排程 ──────────────────────────────────────────────────────

    /// 記下因為這次而延後的排程：寫進紀錄，也寫進補跑名單——重啟後它真的觸發時，
    /// 該話題會看到一句「補跑」。同名的只記一次。沒有進行中的就不記。
    pub fn note_deferred(&self, jobs: Vec<DeferredJob>) {
        if jobs.is_empty() {
            return;
        }
        let mut st = self.lock();
        let Some(rec) = st.current.as_mut() else { return };
        let mut added = Vec::new();
        for j in jobs {
            if !rec.deferred_jobs.iter().any(|d| d.name == j.name) {
                rec.deferred_jobs.push(j.clone());
                added.push(CatchUp { restart_id: rec.id.clone(), kind: rec.kind, job: j });
            }
        }
        if added.is_empty() {
            return;
        }
        let snapshot = rec.clone();
        if let Err(e) = self.write_state(Some(&snapshot)) {
            warn!(target: "kage::restart", "writing restart state failed: {e}");
        }
        for c in &added {
            if let Err(e) = self.append_line(CATCHUP_FILE, c) {
                warn!(target: "kage::restart", job = %c.job.name, "noting a deferred job failed: {e}");
            }
        }
    }

    /// 排程觸發時問：它是不是被重啟延後、現在才跑？是就拿掉這筆、記進
    /// `catchups.jsonl`，回傳給呼叫端在話題說一聲。準時跑到的（重啟比預估早
    /// 結束）只拿掉、不算補跑。太久沒觸發的順手清掉。
    pub fn take_catchup(&self, name: &str, now: DateTime<Utc>) -> Option<CatchUp> {
        let _st = self.lock();
        let path = self.inner.dir.join(CATCHUP_FILE);
        let list: Vec<CatchUp> = read_lines(&path);
        if list.is_empty() {
            return None;
        }
        let (mine, rest): (Vec<CatchUp>, Vec<CatchUp>) = list.into_iter().partition(|c| c.job.name == name);
        let rest: Vec<CatchUp> = rest
            .into_iter()
            .filter(|c| (now - c.job.due_at).num_seconds() <= CATCHUP_KEEP_SECS)
            .collect();
        let rewrite = if rest.is_empty() {
            std::fs::remove_file(&path).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) })
        } else {
            write_lines(&path, &rest)
        };
        if let Err(e) = rewrite {
            warn!(target: "kage::restart", "rewriting the catch-up list failed: {e}");
        }
        let c = mine.into_iter().next()?;
        if (now - c.job.due_at).num_seconds() < CATCHUP_LATE_SECS {
            return None;
        }
        let fired = CatchUpFired {
            restart_id: c.restart_id.clone(),
            name: c.job.name.clone(),
            agent: c.job.agent.clone(),
            due_at: c.job.due_at,
            fired_at: now,
        };
        if let Err(e) = self.append_line(CATCHUP_LOG_FILE, &fired) {
            warn!(target: "kage::restart", "logging a catch-up failed: {e}");
        }
        Some(c)
    }

    /// 改進行中的紀錄並落檔。沒有進行中的就什麼都不做。
    pub fn update(&self, f: impl FnOnce(&mut RestartRecord)) -> Option<RestartRecord> {
        let mut st = self.lock();
        let rec = st.current.as_mut()?;
        f(rec);
        let snapshot = rec.clone();
        if let Err(e) = self.write_state(Some(&snapshot)) {
            warn!(target: "kage::restart", "writing restart state failed: {e}");
        }
        Some(snapshot)
    }

    /// 門關著就把這筆存進等待清單並回 `true`；門開著回 `false`（照常處理）。
    /// 寫不進檔時也回 `false`：寧可照常處理，也不要把訊息弄丟。
    pub fn try_hold(&self, update: HeldUpdate, now: DateTime<Utc>) -> bool {
        let _st = self.lock();
        if !self.is_holding() {
            return false;
        }
        let entry = HeldEntry { held_at: now, update };
        match self.append_line(HELD_FILE, &entry) {
            Ok(()) => true,
            Err(e) => {
                warn!(target: "kage::restart", "holding an update failed — handling it now instead: {e}");
                false
            }
        }
    }

    /// 等待清單現在有幾則（不動它）。
    pub fn held_count(&self) -> usize {
        let _st = self.lock();
        read_lines::<HeldEntry>(&self.inner.dir.join(HELD_FILE)).len()
    }

    /// 回合都做完、要結束舊行程了：記下等了誰、清單幾則，落檔給下一個行程。
    pub fn prepare_stop(&self, waited_for: Vec<String>, now: DateTime<Utc>) -> Option<RestartRecord> {
        let held = self.held_count();
        self.update(|r| {
            r.mark(Phase::Drained, now);
            r.mark(Phase::Stopping, now);
            r.held = held;
            for name in waited_for {
                if !r.waited_for.contains(&name) {
                    r.waited_for.push(name);
                }
            }
        })
    }

    /// 這次不重啟了（例如編譯失敗）：寫進歷史、開門，回傳要馬上照常處理的清單。
    pub fn cancel(&self, reason: &str, now: DateTime<Utc>) -> Option<(RestartRecord, Vec<HeldEntry>)> {
        let mut st = self.lock();
        let mut rec = st.current.take()?;
        rec.mark(Phase::Cancelled, now);
        rec.errors.push(reason.to_string());
        // 跟開機重放同一套：清單先併進重放副本才刪，處理完一則記一則（審查第 2 輪 ②）。
        let held = self.move_held_into_replay();
        rec.held = held.len();
        let held = self.hand_out(&mut st, held);
        self.inner.holding.store(false, Ordering::SeqCst);
        self.finish(&mut st, &rec);
        Some((rec, held))
    }

    /// 交出去重放：同一則的編輯先併進原訊息，交出去的 key 記成還沒做完。已經交出去
    /// 還沒做完、或已經做完的不再交（寫不進副本時它們還留在等待清單裡，見 `done`）。
    fn hand_out(&self, st: &mut GateState, entries: Vec<HeldEntry>) -> Vec<HeldEntry> {
        let entries: Vec<HeldEntry> = entries
            .into_iter()
            .filter(|e| {
                let key = e.key();
                !st.pending.contains(&key) && !st.done.contains(&key)
            })
            .collect();
        let (entries, absorbed) = fold_edits(entries);
        st.pending.extend(entries.iter().map(HeldEntry::key));
        st.absorbed.extend(absorbed);
        entries
    }

    /// 把 `held.jsonl` 接到重放副本後面再刪（寫不進副本就留在原地），回傳接過去的。
    fn move_held_into_replay(&self) -> Vec<HeldEntry> {
        let held_path = self.inner.dir.join(HELD_FILE);
        let more: Vec<HeldEntry> = read_lines(&held_path);
        if more.is_empty() {
            return more;
        }
        let replay_path = self.inner.dir.join(REPLAY_FILE);
        let mut all: Vec<HeldEntry> = read_lines(&replay_path);
        all.extend(more.iter().cloned());
        match write_lines(&replay_path, &all) {
            Ok(()) => {
                let _ = std::fs::remove_file(&held_path);
            }
            Err(e) => warn!(target: "kage::restart", "keeping the replay copy failed — leaving the waiting list in place: {e}"),
        }
        more
    }

    /// 開機時呼叫一次（在開始收 Telegram 更新之前）。上一個行程是照流程重啟的，
    /// 就記下「新行程起來了」、把等待清單交出來，並且**先不開門**：停機期間
    /// Telegram 代存的訊息接下來會進來，要排在清單後面，等 [`RestartGate::next_batch`]
    /// 拿空了才開門。
    pub fn resume_after_boot(&self, now: DateTime<Utc>) -> Option<Resumed> {
        let mut st = self.lock();
        let state_path = self.inner.dir.join(STATE_FILE);
        let text = std::fs::read_to_string(&state_path).ok()?;
        let mut rec: RestartRecord = match serde_json::from_str(&text) {
            Ok(r) => r,
            Err(e) => {
                warn!(target: "kage::restart", "unreadable restart state — ignoring it: {e}");
                let _ = std::fs::rename(&state_path, self.inner.dir.join("state.unreadable.json"));
                return None;
            }
        };
        // 編譯途中重啟（審查第 2 輪 ⑦）：這一次還沒到重啟那一步——不記「新行程起來了」
        // （那是編好、等回合做完之後的事）、門維持開著，交給開機接回建置監看。沒有下指令
        // 那則訊息（舊版寫的紀錄）就沒地方回覆進度，照舊當成重啟回來。
        let building = rec.is_building() && rec.asked_in.is_some();
        if building {
            rec.errors.push("編譯途中 kage 重新啟動過，開機後接回建置監看".to_string());
        }
        // 舊行程在準備途中掛掉（沒走到 Stopping）也一樣接續：清單裡的訊息還是要處理。
        // 已經結束的那一次（重放出去的還沒做完就當掉）時間照舊，不再記一次。
        if !rec.is_finished() && !building {
            rec.mark(Phase::Started, now);
        }
        // 上一次重放到一半又重啟：那份還沒處理完的排在最前面。先把合併後的副本
        // 寫好（暫存檔＋改名）才刪來源：中間被殺，下次開機兩份都還在（重複的靠
        // key 去重），不會兩份都沒了。
        let replay_path = self.inner.dir.join(REPLAY_FILE);
        let held_path = self.inner.dir.join(HELD_FILE);
        let mut held: Vec<HeldEntry> = read_lines(&replay_path);
        held.extend(read_lines::<HeldEntry>(&held_path));
        match write_lines(&replay_path, &held) {
            Ok(()) => {
                let _ = std::fs::remove_file(&held_path);
            }
            Err(e) => warn!(target: "kage::restart", "keeping the replay copy failed — leaving the waiting list in place: {e}"),
        }
        st.replayed.clear();
        // 上一個行程已經處理完的不再交一次（審查第 2 輪 ②）；key 仍記進去重集合，
        // Telegram 重送那一則也不會再處理。
        let done: HashSet<String> = read_lines::<String>(&self.inner.dir.join(REPLAY_DONE_FILE)).into_iter().collect();
        let held: Vec<HeldEntry> =
            dedup(&mut st.replayed, held).into_iter().filter(|e| !done.contains(&e.key())).collect();
        st.done = done;
        if rec.is_finished() && held.is_empty() {
            // 上一次其實都做完了，只是還沒來得及清檔。
            st.replayed.clear();
            st.pending.clear();
            self.settle(&mut st);
            return None;
        }
        if let Err(e) = self.write_state(Some(&rec)) {
            warn!(target: "kage::restart", "writing restart state failed: {e}");
        }
        st.pending.clear();
        st.adopted.clear();
        st.absorbed.clear();
        let held = self.hand_out(&mut st, held);
        st.current = Some(rec.clone());
        if !building {
            self.inner.holding.store(true, Ordering::SeqCst);
        }
        Some(Resumed { record: rec, held, building })
    }

    /// 重放期間又排進來的（停機時 Telegram 代存的訊息）。拿空了就開門、把這次
    /// 寫進歷史，回傳空陣列；清單拿空與開門在同一把鎖裡，中間不會漏接。
    pub fn next_batch(&self, now: DateTime<Utc>) -> Vec<HeldEntry> {
        let mut st = self.lock();
        // 重放期間進來的（多半是停機時 Telegram 代存、已確認的）先接到重放副本
        // 後面再刪來源：交給 handler 之前被殺，下次開機還找得到。
        let more = self.move_held_into_replay();
        let more = dedup(&mut st.replayed, more);
        if !more.is_empty() {
            return self.hand_out(&mut st, more);
        }
        // 等待清單不在這裡刪（Review ②）：副本寫成功時 move_held_into_replay
        // 已經刪了；寫不進去時它是交出去那幾則唯一的一份，等做完才清（見 settle）。
        st.replayed.clear();
        // 先開門：交出去的還在處理也不擋新訊息。重放副本和 state.json 留到它們
        // 都做完才刪（審查第 2 輪 ②，見 settle）。
        self.inner.holding.store(false, Ordering::SeqCst);
        if let Some(mut rec) = st.current.take() {
            let resumed_finished = rec.is_finished();
            rec.mark(Phase::Replayed, now);
            if resumed_finished {
                // 上一個行程已經寫過歷史，這次只是把沒做完的補完。
                self.settle_or_keep(&mut st, &rec);
            } else {
                self.finish(&mut st, &rec);
            }
        } else {
            self.settle(&mut st);
        }
        Vec::new()
    }

    /// 過去每一次（檔案順序＝時間順序）。壞掉的行跳過。
    pub fn history(&self) -> Vec<RestartRecord> {
        read_lines(&self.inner.dir.join(HISTORY_FILE))
    }

    // ── 檔案 ────────────────────────────────────────────────────────────

    /// 這一次結束了（`current` 已經拿掉）：寫進歷史；重放出去的都做完就清檔，
    /// 還沒做完就把結束的紀錄留在 state.json，等 [`RestartGate::settle`] 清。
    ///
    /// 同一次只記一筆（Review ）：寫完歷史、還沒把「結束了」寫進 state.json 就
    /// 當掉，開機會把這一次再結束一次——歷史最後一筆已經是它就不再寫。
    fn finish(&self, st: &mut GateState, rec: &RestartRecord) {
        // id 只到秒：同一秒裡兩次各自的操作（例如兩次很快就失敗的建置）id 一樣，再比
        // 下指令的時間（帶奈秒；同一次重新結束時不會變）才分得出來（Review P2）。
        let already = self
            .history()
            .last()
            .is_some_and(|last| last.id == rec.id && last.requested_at() == rec.requested_at());
        if !already {
            if let Err(e) = self.append_line(HISTORY_FILE, rec) {
                warn!(target: "kage::restart", "appending restart history failed: {e}");
            }
        }
        self.settle_or_keep(st, rec);
    }

    fn settle_or_keep(&self, st: &mut GateState, rec: &RestartRecord) {
        if st.pending.is_empty() {
            self.settle(st);
        } else if let Err(e) = self.write_state(Some(rec)) {
            warn!(target: "kage::restart", "keeping the finished restart state failed: {e}");
        }
    }

    fn write_state(&self, rec: Option<&RestartRecord>) -> std::io::Result<()> {
        let path = self.inner.dir.join(STATE_FILE);
        let Some(rec) = rec else {
            return match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            };
        };
        std::fs::create_dir_all(&self.inner.dir)?;
        let tmp = self.inner.dir.join("state.json.tmp");
        let body = serde_json::to_string_pretty(rec).map_err(std::io::Error::other)?;
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, &path)
    }

    fn append_line<T: Serialize>(&self, file: &str, value: &T) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.inner.dir)?;
        let line = serde_json::to_string(value).map_err(std::io::Error::other)?;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.inner.dir.join(file))?;
        writeln!(f, "{line}")?;
        f.sync_data()
    }

}

fn dedup(seen: &mut HashSet<String>, entries: Vec<HeldEntry>) -> Vec<HeldEntry> {
    entries.into_iter().filter(|e| seen.insert(e.key())).collect()
}

fn read_lines<T: for<'de> Deserialize<'de>>(path: &Path) -> Vec<T> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| match serde_json::from_str(l) {
            Ok(v) => Some(v),
            Err(e) => {
                warn!(target: "kage::restart", file = %path.display(), "skipping unreadable line: {e}");
                None
            }
        })
        .collect()
}

fn write_lines<T: Serialize>(path: &Path, values: &[T]) -> std::io::Result<()> {
    if values.is_empty() {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut body = String::new();
    for v in values {
        body.push_str(&serde_json::to_string(v).map_err(std::io::Error::other)?);
        body.push('\n');
    }
    // 暫存檔＋改名：寫到一半被殺不會留下半份。
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

// ── 通知文字 ────────────────────────────────────────────────────────────

fn hhmm(t: DateTime<Utc>, tz: &FixedOffset) -> String {
    t.with_timezone(tz).format("%H:%M").to_string()
}

fn eta_line(expected_back: Option<DateTime<Utc>>, tz: &FixedOffset) -> String {
    match expected_back {
        Some(t) => format!("預計 {} 前恢復（目前的工作做完之後）。", hhmm(t, tz)),
        None => "這是第一次，還沒有估計要多久。".to_string(),
    }
}

/// `/deploy` 編譯中：訊息照常處理；排程的回合延到重啟後補跑（純提醒照常）。
pub fn building_text(expected_back: Option<DateTime<Utc>>, tz: &FixedOffset) -> String {
    format!(
        "🔄 kage 正在重新建置：編譯期間照常服務，排程的工作延到重啟後補跑（純提醒照常準時）；\
         編好後會等目前的工作做完再重啟，那段時間的訊息和按鈕會先排隊，重啟後依序處理。{}",
        eta_line(expected_back, tz)
    )
}

/// `/deploy` 編好了，等目前的工作做完就重啟換上新版。
pub fn built_text(rev: &str, expected_back: Option<DateTime<Utc>>, tz: &FixedOffset) -> String {
    let rev = if rev.is_empty() { String::new() } else { format!("（{rev}）") };
    format!(
        "🔄 kage 新版編好了{rev}：等目前的工作做完就重啟換上；這段時間的訊息、按鈕和排程會先排隊，\
         重啟後依序處理，不用重傳。{}",
        eta_line(expected_back, tz)
    )
}

/// 準備重啟中（`/restart`，或 `/deploy` 編好之後）。
pub fn preparing_text(kind: RestartKind, expected_back: Option<DateTime<Utc>>, tz: &FixedOffset) -> String {
    let verb = kind.label();
    format!(
        "🔄 kage 準備{verb}：等目前的工作做完就{verb}；這段時間的訊息、按鈕和排程會先排隊，\
         {verb}後依序處理，不用重傳。{}",
        eta_line(expected_back, tz)
    )
}

/// 重啟完畢後，把同一則通知改成這樣。更新筆記在 main agent 的話題（名字來自設定）。
pub fn done_text(
    kind: RestartKind,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    main_agent: &str,
    tz: &FixedOffset,
) -> String {
    format!(
        "✅ kage 已{}完畢（{}–{}）；更新了什麼請到「{main_agent}」看更新筆記。",
        kind.label(),
        hhmm(from, tz),
        hhmm(to, tz)
    )
}

/// 這次沒有重啟（例如編譯失敗）。
pub fn cancelled_text(kind: RestartKind, reason: &str) -> String {
    format!(
        "↩️ kage 這次沒有{}（{reason}），照常服務；剛剛排隊的訊息現在開始處理。",
        kind.label()
    )
}

/// `/joblist` 最上面那一行（G2）：門關著＝在等回合；門開著＝還在編譯。
pub fn joblist_line(rec: &RestartRecord, holding: bool, waiting: usize) -> String {
    match (rec.kind, holding) {
        (RestartKind::Deploy, false) => "🔄 正在重新建置（編譯中，照常服務；排程的工作延到重啟後補跑）".to_string(),
        (kind, true) if waiting > 0 => format!("🔄 準備{}中：還在等 {waiting} 個回合做完", kind.label()),
        (kind, _) => format!("🔄 準備{}中：沒有在等的回合，馬上就好", kind.label()),
    }
}

/// 等待清單裡放超過一天的（G3）：重放前在原處照實說一聲，不默默處理也不丟。
pub fn stale_note(held_at: DateTime<Utc>, now: DateTime<Utc>, tz: &FixedOffset) -> String {
    let hours = (now - held_at).num_hours();
    format!(
        "⏳ 這則是 {} 在 kage 重啟期間排進等待清單的，過了 {hours} 小時才輪到，現在開始處理；內容可能已經過時。",
        held_at.with_timezone(tz).format("%m/%d %H:%M")
    )
}

/// 被重啟延後的排程現在補跑（A3）：在它的話題用 kage 的名義說一句。
pub fn catch_up_text(c: &CatchUp, tz: &FixedOffset) -> String {
    format!(
        "⏰ 補跑：這個排程原定 {}，剛好遇到 kage {}，現在補跑。",
        hhmm(c.job.due_at, tz),
        c.kind.label()
    )
}

/// 按鈕被排隊時，按的人馬上看到的提示（Telegram 的小浮框）。
pub const CALLBACK_HELD_TOAST: &str = "kage 準備重啟中，這個按鈕重啟後會處理。";

/// 轉送按鈕在準備重啟中被按時的說明（不排隊，見 [`callback_refused`]）。
pub const XFER_REFUSED_TOAST: &str =
    "kage 正在準備重啟，轉送的內容重啟後就找不回來，所以這次沒有轉。請等重啟完，再到建議的話題問一次。";

/// 選單按鈕在準備重啟中被按時的說明（不排隊，見 [`callback_refused`]）。
pub const MENU_REFUSED_TOAST: &str =
    "kage 正在準備重啟，這次沒有執行選單。選單重啟後就逾時了，請等重啟完再打一次 /menu。";

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2030, 1, 2, h, m, s).unwrap()
    }

    fn tz() -> FixedOffset {
        FixedOffset::east_opt(8 * 3600).unwrap()
    }

    fn text_message(chat: i64, id: i32, thread: i32, text: &str) -> Message {
        serde_json::from_value(serde_json::json!({
            "message_id": id,
            "message_thread_id": thread,
            "is_topic_message": true,
            "date": 1_893_456_000,
            "chat": {"id": chat, "type": "supergroup", "title": "測試群", "is_forum": true},
            "from": {"id": 4242, "is_bot": false, "first_name": "測試"},
            "text": text
        }))
        .expect("a forum text message parses")
    }

    fn callback(id: &str, data: &str) -> CallbackQuery {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "from": {"id": 4242, "is_bot": false, "first_name": "測試"},
            "chat_instance": "ci",
            "data": data
        }))
        .expect("a callback parses")
    }

    fn gate() -> (tempfile::TempDir, RestartGate) {
        let dir = tempfile::tempdir().unwrap();
        let g = RestartGate::new(dir.path().join(DIR_REL));
        (dir, g)
    }

    #[test]
    fn the_door_is_open_until_a_restart_begins() {
        let (_d, g) = gate();
        assert!(!g.is_holding());
        assert!(!g.try_hold(HeldUpdate::Message(text_message(-1, 1, 2, "嗨")), t(1, 0, 0)));
        assert_eq!(g.held_count(), 0, "an open door holds nothing");
        g.begin(RestartKind::Restart, "owner", t(1, 0, 0)).unwrap();
        assert!(g.is_holding());
        assert!(g.try_hold(HeldUpdate::Message(text_message(-1, 2, 2, "嗨")), t(1, 0, 5)));
        assert_eq!(g.held_count(), 1);
    }

    #[test]
    fn a_second_restart_does_not_start_over() {
        let (_d, g) = gate();
        let first = g.begin(RestartKind::Restart, "owner", t(1, 0, 0)).unwrap();
        match g.begin(RestartKind::Deploy, "owner", t(1, 0, 9)) {
            Err(BeginError::AlreadyInProgress(cur)) => assert_eq!(cur.id, first.id),
            other => panic!("expected AlreadyInProgress, got {other:?}"),
        }
    }

    #[test]
    fn held_updates_survive_into_the_next_process_in_order() {
        let (d, g) = gate();
        g.begin(RestartKind::Restart, "owner", t(1, 0, 0)).unwrap();
        g.try_hold(HeldUpdate::Message(text_message(-1, 10, 2, "第一則")), t(1, 0, 1));
        g.try_hold(HeldUpdate::Callback(callback("q1", "cal+:3")), t(1, 0, 2));
        g.try_hold(HeldUpdate::Message(text_message(-1, 11, 5, "第二則")), t(1, 0, 3));
        g.prepare_stop(vec!["甲".into()], t(1, 2, 0)).unwrap();

        // A brand-new gate over the same directory is what the next process sees.
        let next = RestartGate::new(d.path().join(DIR_REL));
        assert!(!next.is_holding(), "nothing is held before resume");
        let resumed = next.resume_after_boot(t(1, 2, 20)).expect("a restart was in progress");
        assert!(next.is_holding(), "the door stays shut while the list is replayed");
        assert_eq!(resumed.record.held, 3);
        assert_eq!(resumed.record.waited_for, vec!["甲".to_string()]);
        assert_eq!(resumed.record.down_secs(), Some(20));
        let keys: Vec<String> = resumed.held.iter().map(HeldEntry::key).collect();
        assert_eq!(keys, ["m:-1:10", "c:q1", "m:-1:11"], "same order as they arrived");
        match &resumed.held[0].update {
            HeldUpdate::Message(m) => {
                assert_eq!(m.text(), Some("第一則"));
                assert_eq!(m.thread_id, Some(2), "the topic survives the round trip");
            }
            other => panic!("expected a message, got {other:?}"),
        }
    }

    #[test]
    fn telegram_redelivery_of_a_held_update_is_not_handled_twice() {
        let (d, g) = gate();
        g.begin(RestartKind::Restart, "owner", t(1, 0, 0)).unwrap();
        g.try_hold(HeldUpdate::Message(text_message(-1, 10, 2, "一次")), t(1, 0, 1));
        g.prepare_stop(vec![], t(1, 1, 0));
        let next = RestartGate::new(d.path().join(DIR_REL));
        let resumed = next.resume_after_boot(t(1, 1, 10)).unwrap();
        assert_eq!(resumed.held.len(), 1);
        // The backlog Telegram kept while kage was down arrives during replay —
        // including the last unconfirmed batch again — and queues behind it.
        assert!(next.try_hold(HeldUpdate::Message(text_message(-1, 10, 2, "一次")), t(1, 1, 11)));
        assert!(next.try_hold(HeldUpdate::Message(text_message(-1, 12, 2, "停機時傳的")), t(1, 1, 11)));
        let batch = next.next_batch(t(1, 1, 12));
        let keys: Vec<String> = batch.iter().map(HeldEntry::key).collect();
        assert_eq!(keys, ["m:-1:12"], "the duplicate is dropped, the new one kept");
        assert!(next.is_holding(), "still replaying");
        assert!(next.next_batch(t(1, 1, 13)).is_empty());
        assert!(!next.is_holding(), "an empty batch opens the door");
    }

    #[test]
    fn opening_the_door_writes_the_history_and_clears_the_state() {
        let (d, g) = gate();
        g.begin(RestartKind::Deploy, "owner", t(1, 0, 0)).unwrap();
        g.update(|r| {
            r.mark(Phase::BuildStarted, t(1, 0, 0));
            r.mark(Phase::BuildDone, t(1, 5, 0));
        });
        g.prepare_stop(vec![], t(1, 6, 0));
        let next = RestartGate::new(d.path().join(DIR_REL));
        next.resume_after_boot(t(1, 6, 30)).unwrap();
        assert!(next.next_batch(t(1, 6, 31)).is_empty());
        let hist = next.history();
        assert_eq!(hist.len(), 1);
        let rec = &hist[0];
        assert_eq!(rec.build_secs(), Some(300));
        assert_eq!(rec.down_secs(), Some(30));
        assert_eq!(rec.drain_secs(), Some(60));
        assert!(rec.at(Phase::Replayed).is_some());
        assert!(next.current().is_none());
        assert!(
            RestartGate::new(d.path().join(DIR_REL)).resume_after_boot(t(2, 0, 0)).is_none(),
            "a finished restart is not resumed a second time"
        );
    }

    #[test]
    fn a_replay_cut_short_by_another_restart_is_picked_up_first() {
        let (d, g) = gate();
        g.begin(RestartKind::Restart, "owner", t(1, 0, 0)).unwrap();
        g.try_hold(HeldUpdate::Message(text_message(-1, 1, 2, "舊")), t(1, 0, 1));
        g.prepare_stop(vec![], t(1, 0, 2));
        let second = RestartGate::new(d.path().join(DIR_REL));
        second.resume_after_boot(t(1, 0, 10)).unwrap();
        // Killed before replaying anything; meanwhile one more arrived.
        second.try_hold(HeldUpdate::Message(text_message(-1, 2, 2, "新")), t(1, 0, 11));
        let third = RestartGate::new(d.path().join(DIR_REL));
        let resumed = third.resume_after_boot(t(1, 0, 30)).unwrap();
        let keys: Vec<String> = resumed.held.iter().map(HeldEntry::key).collect();
        assert_eq!(keys, ["m:-1:1", "m:-1:2"]);
    }

    fn exists(d: &tempfile::TempDir, file: &str) -> bool {
        d.path().join(DIR_REL).join(file).exists()
    }

    /// 審查第 2 輪 ②：清單拿空先開門，但重放副本和 state.json 留到交出去的每一則
    /// 都處理完。中途當掉，下次開機只接回沒做完的，也不再寫一次歷史。
    #[test]
    fn a_replay_copy_outlives_the_open_door_until_every_entry_is_handled() {
        let (d, g) = gate();
        g.begin(RestartKind::Restart, "owner", t(1, 0, 0)).unwrap();
        g.try_hold(HeldUpdate::Message(text_message(-1, 1, 2, "做完的")), t(1, 0, 1));
        g.try_hold(HeldUpdate::Message(text_message(-1, 2, 2, "還在等話題鎖")), t(1, 0, 2));
        g.prepare_stop(vec![], t(1, 0, 3));
        let next = RestartGate::new(d.path().join(DIR_REL));
        let resumed = next.resume_after_boot(t(1, 0, 10)).unwrap();
        let w1 = next.start_replay(&resumed.held[0], t(1, 0, 10));
        let w2 = next.start_replay(&resumed.held[1], t(1, 0, 11));
        w1.handled();
        assert!(next.next_batch(t(1, 0, 12)).is_empty());
        assert!(!next.is_holding(), "the door opens once the list is handed out");
        assert_eq!(next.history().len(), 1);
        assert!(exists(&d, STATE_FILE) && exists(&d, REPLAY_FILE), "kept while one is still being handled");
        // 當掉：第二則的處理流程沒做完，guard 永遠不會被丟掉。
        std::mem::forget(w2);
        let third = RestartGate::new(d.path().join(DIR_REL));
        let again = third.resume_after_boot(t(1, 1, 0)).expect("the unhandled one comes back");
        let keys: Vec<String> = again.held.iter().map(HeldEntry::key).collect();
        assert_eq!(keys, ["m:-1:2"], "the handled one is not handled twice");
        assert!(again.record.is_finished(), "the restart itself was already over");
        third.start_replay(&again.held[0], t(1, 1, 1)).handled();
        assert!(third.next_batch(t(1, 1, 2)).is_empty());
        assert_eq!(third.history().len(), 1, "the history is not written twice");
        assert!(!exists(&d, STATE_FILE) && !exists(&d, REPLAY_FILE) && !exists(&d, REPLAY_DONE_FILE));
        assert!(RestartGate::new(d.path().join(DIR_REL)).resume_after_boot(t(1, 2, 0)).is_none());
    }

    /// Review ：寫完歷史、還沒把「結束了」寫進 state.json 就當掉——開機把這一次
    /// 再結束一次，歷史不重複記。
    #[test]
    fn a_crash_right_after_writing_the_history_does_not_write_it_twice() {
        let (d, g) = gate();
        g.begin(RestartKind::Restart, "owner", t(1, 0, 0)).unwrap();
        g.try_hold(HeldUpdate::Message(text_message(-1, 1, 2, "還在處理")), t(1, 0, 1));
        g.prepare_stop(vec![], t(1, 0, 2));
        let next = RestartGate::new(d.path().join(DIR_REL));
        let resumed = next.resume_after_boot(t(1, 0, 10)).unwrap();
        let state = d.path().join(DIR_REL).join(STATE_FILE);
        let before = std::fs::read_to_string(&state).unwrap();
        let w = next.start_replay(&resumed.held[0], t(1, 0, 10));
        assert!(next.next_batch(t(1, 0, 11)).is_empty());
        assert_eq!(next.history().len(), 1);
        // 當掉：歷史寫了，state.json 還是「沒結束」那一份。
        std::fs::write(&state, before).unwrap();
        std::mem::forget(w);
        let third = RestartGate::new(d.path().join(DIR_REL));
        let again = third.resume_after_boot(t(1, 1, 0)).expect("the unhandled one comes back");
        assert!(!again.record.is_finished(), "precondition: the state never heard it was over");
        third.start_replay(&again.held[0], t(1, 1, 1)).handled();
        assert!(third.next_batch(t(1, 1, 2)).is_empty());
        assert_eq!(third.history().len(), 1, "one restart, one line in the history");
    }

    /// Review ：清檔時先刪等待清單、再刪重放副本、最後才刪做完清單——刪到一半
    /// 當掉，留下的都還查得到做完了。Review P2：前兩個都刪掉了才刪做完清單。
    #[test]
    fn settle_removes_the_done_list_last() {
        let src = include_str!("restart_gate.rs");
        let body = &src[..src.find("#[cfg(test)]").expect("tests")];
        let at = body.find("    fn settle(&self, st: &mut GateState) {").expect("settle");
        let f = &body[at..];
        let f = &f[..f.find("\n    }\n").expect("fn end")];
        // A call that was commented out must not count as a call: look at the
        // code only (whole-line and trailing `//` comments dropped).
        let f: String = f
            .lines()
            .map(|l| l.find("//").map_or(l, |i| &l[..i]))
            .collect::<Vec<_>>()
            .join("\n");
        let copies = f.find(&["for f in [", "HELD_FILE, REPLAY_FILE]"].concat()).expect("held → replay copy");
        let gone = f.find(&["if copies_", "gone {"].concat()).expect("only once both are gone");
        let done = f.find(&["remove_file(self.inner.dir.join(", "REPLAY_DONE_FILE))"].concat()).expect("then the done list");
        assert!(copies < gone && gone < done, "held → replay copy → done list");
    }

    /// Review P2：重放副本刪不掉（暫時的讀寫錯誤）時，做完清單要留著——殘留的副本
    /// 下次開機會再讀進來，靠它才知道裡面的都做完了、不再交一次。
    #[test]
    fn the_done_list_stays_when_the_replay_copy_cannot_be_removed() {
        let (d, g) = gate();
        g.begin(RestartKind::Restart, "owner", t(1, 0, 0)).unwrap();
        g.try_hold(HeldUpdate::Message(text_message(-1, 1, 2, "一則")), t(1, 0, 1));
        g.prepare_stop(vec![], t(1, 0, 2));
        let next = RestartGate::new(d.path().join(DIR_REL));
        let resumed = next.resume_after_boot(t(1, 0, 10)).unwrap();
        let w = next.start_replay(&resumed.held[0], t(1, 0, 10));
        assert!(next.next_batch(t(1, 0, 11)).is_empty());
        // 副本換成刪不掉的東西（目錄）：remove_file 回的錯不是「不存在」。
        let copy = d.path().join(DIR_REL).join(REPLAY_FILE);
        std::fs::remove_file(&copy).unwrap();
        std::fs::create_dir(&copy).unwrap();
        w.handled();
        let done = std::fs::read_to_string(d.path().join(DIR_REL).join(REPLAY_DONE_FILE)).expect("the done list stays");
        assert!(done.contains(&resumed.held[0].key()), "{done}");
    }

    /// Review P2：同一秒裡兩次各自的操作（id 一樣）各記一筆。同一次重新結束只記
    /// 一筆由上面 `a_crash_right_after_writing_the_history_does_not_write_it_twice` 管。
    #[test]
    fn two_builds_in_the_same_second_are_both_in_the_history() {
        let (_d, g) = gate();
        let ms = chrono::Duration::milliseconds;
        let first = g.begin_build("owner", t(1, 0, 0) + ms(100)).unwrap();
        g.cancel("編譯失敗", t(1, 0, 0) + ms(200)).unwrap();
        let second = g.begin_build("owner", t(1, 0, 0) + ms(300)).unwrap();
        assert_eq!(first.id, second.id, "precondition: the id only goes down to the second");
        g.cancel("編譯失敗", t(1, 0, 0) + ms(400)).unwrap();
        assert_eq!(g.history().len(), 2, "two separate builds, two lines");
    }

    /// 同上，正常情況：最後一則處理完，副本、做完清單、state.json 一起清掉。
    #[test]
    fn the_replay_copy_goes_once_the_last_entry_is_handled() {
        let (d, g) = gate();
        g.begin(RestartKind::Restart, "owner", t(1, 0, 0)).unwrap();
        g.try_hold(HeldUpdate::Message(text_message(-1, 1, 2, "一則")), t(1, 0, 1));
        g.prepare_stop(vec![], t(1, 0, 2));
        let next = RestartGate::new(d.path().join(DIR_REL));
        let resumed = next.resume_after_boot(t(1, 0, 10)).unwrap();
        let w = next.start_replay(&resumed.held[0], t(1, 0, 10));
        assert!(next.next_batch(t(1, 0, 11)).is_empty());
        assert!(exists(&d, STATE_FILE) && exists(&d, REPLAY_FILE));
        w.handled();
        assert!(!exists(&d, STATE_FILE) && !exists(&d, REPLAY_FILE) && !exists(&d, REPLAY_DONE_FILE));
        assert!(RestartGate::new(d.path().join(DIR_REL)).resume_after_boot(t(1, 1, 0)).is_none());
    }

    /// 相簿照片：handler 返回時照片還在記憶體緩衝，「做完」等延遲派送記。
    #[test]
    fn a_replayed_album_photo_is_done_only_once_the_album_is_dispatched() {
        let (d, g) = gate();
        g.begin(RestartKind::Restart, "owner", t(1, 0, 0)).unwrap();
        let photo = text_message(-1, 7, 2, "相簿第一張");
        g.try_hold(HeldUpdate::Message(photo.clone()), t(1, 0, 1));
        g.prepare_stop(vec![], t(1, 0, 2));
        let next = RestartGate::new(d.path().join(DIR_REL));
        let resumed = next.resume_after_boot(t(1, 0, 10)).unwrap();
        let w = next.start_replay(&resumed.held[0], t(1, 0, 10));
        next.adopt_replay(&photo);
        w.handled();
        assert!(next.next_batch(t(1, 0, 11)).is_empty());
        assert!(exists(&d, REPLAY_FILE), "still waiting for the album to go out");
        next.replay_done(&[message_key(&photo)]);
        assert!(!exists(&d, REPLAY_FILE) && !exists(&d, STATE_FILE));
    }

    /// 取消（編譯失敗）也一樣：清單先併進副本，處理完才刪；中途當掉開機接回，
    /// 不再寫一次歷史。
    #[test]
    fn a_cancelled_restart_keeps_its_list_on_disk_until_handled() {
        let (d, g) = gate();
        g.begin(RestartKind::Deploy, "owner", t(1, 0, 0)).unwrap();
        g.try_hold(HeldUpdate::Message(text_message(-1, 1, 2, "等")), t(1, 0, 1));
        let (_rec, held) = g.cancel("編譯失敗", t(1, 3, 0)).unwrap();
        assert!(!exists(&d, HELD_FILE) && exists(&d, REPLAY_FILE));
        std::mem::forget(g.start_replay(&held[0], t(1, 3, 0)));
        let next = RestartGate::new(d.path().join(DIR_REL));
        let again = next.resume_after_boot(t(1, 4, 0)).expect("the cancelled list comes back");
        assert_eq!(again.held.len(), 1);
        assert!(again.record.is_finished());
        next.start_replay(&again.held[0], t(1, 4, 1)).handled();
        assert!(next.next_batch(t(1, 4, 2)).is_empty());
        assert_eq!(next.history().len(), 1);
        assert!(!exists(&d, STATE_FILE) && !exists(&d, REPLAY_FILE));
    }

    /// Review ①：「做完」只在處理流程回來後顯式記。重放任務被取消（關機時
    /// runtime 丟掉還在等話題鎖的任務）guard 只是被丟掉——登記撤掉，但不算做完：
    /// 副本留著，下次開機照樣交出去。
    #[test]
    fn a_replay_dropped_before_its_handler_returns_is_not_done() {
        let (d, g) = gate();
        g.begin(RestartKind::Restart, "owner", t(1, 0, 0)).unwrap();
        g.try_hold(HeldUpdate::Message(text_message(-1, 1, 2, "還在等話題鎖")), t(1, 0, 1));
        g.prepare_stop(vec![], t(1, 0, 2));
        let next = RestartGate::new(d.path().join(DIR_REL));
        let resumed = next.resume_after_boot(t(1, 0, 10)).unwrap();
        let w = next.start_replay(&resumed.held[0], t(1, 0, 10));
        assert!(next.next_batch(t(1, 0, 11)).is_empty());
        drop(w);
        assert_eq!(next.updates_in_progress(), 0, "the registration goes with the guard");
        assert!(exists(&d, REPLAY_FILE) && exists(&d, STATE_FILE), "a cancelled replay is not done");
        let again = RestartGate::new(d.path().join(DIR_REL)).resume_after_boot(t(1, 1, 0)).expect("it comes back");
        let keys: Vec<String> = again.held.iter().map(HeldEntry::key).collect();
        assert_eq!(keys, ["m:-1:1"], "handed out again on the next boot");
    }

    /// 重放期間進來一則、重放副本卻寫不進去（磁碟滿）：等待清單是它唯一的一份。
    fn a_list_whose_copy_cannot_be_written() -> (tempfile::TempDir, RestartGate, Vec<HeldEntry>, PathBuf) {
        let (d, g) = gate();
        g.begin(RestartKind::Restart, "owner", t(1, 0, 0)).unwrap();
        g.prepare_stop(vec![], t(1, 0, 1));
        let next = RestartGate::new(d.path().join(DIR_REL));
        next.resume_after_boot(t(1, 0, 10)).unwrap();
        assert!(next.try_hold(HeldUpdate::Message(text_message(-1, 9, 2, "停機時送的")), t(1, 0, 11)));
        // 重放副本的暫存檔名被一個資料夾佔住：副本寫不出來。
        let squat = d.path().join(DIR_REL).join(format!("{REPLAY_FILE}.tmp"));
        std::fs::create_dir_all(&squat).unwrap();
        let batch = next.next_batch(t(1, 0, 12));
        assert_eq!(batch.len(), 1);
        (d, next, batch, squat)
    }

    /// Review ②：副本寫不進去時，下一輪拿空、開門也不能刪等待清單——交出去的
    /// 那則還在等話題鎖時當掉，下次開機要找得到它。
    #[test]
    fn a_waiting_list_without_a_copy_survives_the_open_door() {
        let (d, next, batch, _squat) = a_list_whose_copy_cannot_be_written();
        let w = next.start_replay(&batch[0], t(1, 0, 12));
        assert!(next.next_batch(t(1, 0, 13)).is_empty(), "the list is handed out: the door opens");
        assert!(!next.is_holding());
        assert!(exists(&d, HELD_FILE), "no copy on disk → the waiting list is the only one left");
        // 這時當掉：處理流程沒做完，guard 永遠不會被丟掉。
        std::mem::forget(w);
        let again = RestartGate::new(d.path().join(DIR_REL)).resume_after_boot(t(1, 1, 0)).expect("it comes back");
        let keys: Vec<String> = again.held.iter().map(HeldEntry::key).collect();
        assert_eq!(keys, ["m:-1:9"]);
    }

    /// 同上，正常做完：最後一則做完時等待清單跟副本一起清掉——不清的話，下一次重啟
    /// 開機會把它當成新的再交一次。
    #[test]
    fn a_waiting_list_without_a_copy_goes_once_its_entries_are_handled() {
        let (d, next, batch, squat) = a_list_whose_copy_cannot_be_written();
        let w = next.start_replay(&batch[0], t(1, 0, 12));
        assert!(next.next_batch(t(1, 0, 13)).is_empty());
        w.handled();
        for f in [HELD_FILE, REPLAY_FILE, REPLAY_DONE_FILE, STATE_FILE] {
            assert!(!exists(&d, f), "{f} is cleared once everything handed out is handled");
        }
        std::fs::remove_dir(&squat).unwrap();
        next.begin(RestartKind::Restart, "owner", t(1, 5, 0)).unwrap();
        assert!(next.try_hold(HeldUpdate::Message(text_message(-1, 10, 2, "下一次重啟")), t(1, 5, 1)));
        next.prepare_stop(vec![], t(1, 5, 2));
        let after = RestartGate::new(d.path().join(DIR_REL)).resume_after_boot(t(1, 6, 0)).unwrap();
        let keys: Vec<String> = after.held.iter().map(HeldEntry::key).collect();
        assert_eq!(keys, ["m:-1:10"], "the one handled last time is not handed out again");
    }

    /// 同上：門開著時又來一次 /deploy、編不過取消——留在等待清單裡、已經交出去的那則
    /// 不能再交一次。
    #[test]
    fn a_cancel_does_not_hand_out_again_what_is_still_being_handled() {
        let (_d, next, batch, _squat) = a_list_whose_copy_cannot_be_written();
        let _w = next.start_replay(&batch[0], t(1, 0, 12));
        assert!(next.next_batch(t(1, 0, 13)).is_empty());
        next.begin_build("owner", t(1, 1, 0)).unwrap();
        let (_rec, held) = next.cancel("編譯失敗", t(1, 2, 0)).unwrap();
        assert!(held.is_empty(), "the one still being handled is not handed out twice");
    }

    fn edited_message(chat: i64, id: i32, thread: i32, text: &str, edit_date: i64) -> Message {
        let mut v = serde_json::to_value(text_message(chat, id, thread, text)).unwrap();
        v["edit_date"] = serde_json::json!(edit_date);
        serde_json::from_value(v).expect("an edited message parses")
    }

    fn entry(update: HeldUpdate) -> HeldEntry {
        HeldEntry { held_at: t(1, 0, 0), update }
    }

    fn text_of(e: &HeldEntry) -> Option<&str> {
        match &e.update {
            HeldUpdate::Message(m) | HeldUpdate::EditedMessage(m) => m.text(),
            HeldUpdate::Callback(_) => None,
        }
    }

    /// 審查第 2 輪 ⑤：清單裡同一則的編輯併進原訊息、留在原位置；最後一次編輯為準；
    /// 原訊息不在清單裡的編輯照舊留著。
    #[test]
    fn edits_are_folded_into_their_original_in_the_list() {
        let (out, absorbed) = fold_edits(vec![
            entry(HeldUpdate::Message(text_message(-1, 5, 2, "附件＋原文"))),
            entry(HeldUpdate::Callback(callback("q1", "cal+:3"))),
            entry(HeldUpdate::EditedMessage(edited_message(-1, 5, 2, "改一次", 1_893_456_100))),
            entry(HeldUpdate::EditedMessage(edited_message(-1, 4, 2, "門關前就處理過的那則", 1_893_456_110))),
            entry(HeldUpdate::EditedMessage(edited_message(-1, 5, 2, "改第二次", 1_893_456_120))),
        ]);
        let keys: Vec<String> = out.iter().map(HeldEntry::key).collect();
        assert_eq!(keys, ["m:-1:5", "c:q1", "e:-1:4:1893456110"], "the edits of #5 are gone, #4's stays");
        assert_eq!(text_of(&out[0]), Some("改第二次"), "the original carries the last edit");
        assert_eq!(absorbed["m:-1:5"], ["e:-1:5:1893456100", "e:-1:5:1893456120"]);
    }

    /// 同上，接在閘門上：開機交出去的是併好的那一則；它做完，併進去的編輯也記成
    /// 做完——之後當掉，編輯不會被單獨再處理一次。
    #[test]
    fn a_folded_edit_is_done_together_with_its_original() {
        let (d, g) = gate();
        g.begin(RestartKind::Restart, "owner", t(1, 0, 0)).unwrap();
        g.try_hold(HeldUpdate::Message(text_message(-1, 5, 2, "原文")), t(1, 0, 1));
        g.try_hold(HeldUpdate::Callback(callback("q1", "cal+:3")), t(1, 0, 2));
        g.try_hold(HeldUpdate::EditedMessage(edited_message(-1, 5, 2, "改過", 1_893_456_100)), t(1, 0, 3));
        g.prepare_stop(vec![], t(1, 0, 4));
        let next = RestartGate::new(d.path().join(DIR_REL));
        let resumed = next.resume_after_boot(t(1, 0, 10)).unwrap();
        let keys: Vec<String> = resumed.held.iter().map(HeldEntry::key).collect();
        assert_eq!(keys, ["m:-1:5", "c:q1"]);
        assert_eq!(text_of(&resumed.held[0]), Some("改過"));
        next.start_replay(&resumed.held[0], t(1, 0, 10)).handled();
        std::mem::forget(next.start_replay(&resumed.held[1], t(1, 0, 11)));
        assert!(next.next_batch(t(1, 0, 12)).is_empty());
        let after = RestartGate::new(d.path().join(DIR_REL));
        let again = after.resume_after_boot(t(1, 1, 0)).expect("the unhandled button comes back");
        let keys: Vec<String> = again.held.iter().map(HeldEntry::key).collect();
        assert_eq!(keys, ["c:q1"], "the folded edit is not replayed on its own");
    }

    /// 原訊息在開機那批、編輯在下一批（停機時改的，Telegram 開機後才送）時用：開機
    /// 交出原訊息，回傳重放它的 guard 和閘門。
    fn an_original_being_replayed() -> (tempfile::TempDir, RestartGate, WorkGuard) {
        let (d, g) = gate();
        g.begin(RestartKind::Restart, "owner", t(1, 0, 0)).unwrap();
        g.try_hold(HeldUpdate::Message(text_message(-1, 5, 2, "帶附件的原文")), t(1, 0, 1));
        g.prepare_stop(vec![], t(1, 0, 2));
        let next = RestartGate::new(d.path().join(DIR_REL));
        let resumed = next.resume_after_boot(t(1, 0, 10)).unwrap();
        let w = next.start_replay(&resumed.held[0], t(1, 0, 10));
        (d, next, w)
    }

    /// Review ③：編輯在下一批才到、原訊息還沒處理完——看得出來；處理完就不算。
    /// 原訊息不是重放出來的（別則訊息）不算。
    #[test]
    fn an_edit_sees_its_original_still_being_replayed() {
        let (_d, g, w) = an_original_being_replayed();
        assert!(g.original_still_replaying(&edited_message(-1, 5, 2, "改過", 1_893_456_100)));
        assert!(!g.original_still_replaying(&edited_message(-1, 6, 2, "別則", 1_893_456_100)));
        w.handled();
        assert!(!g.original_still_replaying(&edited_message(-1, 5, 2, "改過", 1_893_456_100)));
    }

    /// Review ②：同一則改了兩次，只有最新那次算數；最新那次處理完就清掉號碼，
    /// 舊的之後才醒也查不到、照樣不算；別則訊息的號碼互不影響。
    #[test]
    fn only_the_latest_edit_of_a_message_counts() {
        let (_d, g) = gate();
        let first = edited_message(-1, 5, 2, "第一次改", 1_893_456_100);
        let second = edited_message(-1, 5, 2, "第二次改", 1_893_456_200);
        let other = edited_message(-1, 6, 2, "別則", 1_893_456_100);
        let (a, b, c) = (g.edit_ticket(&first), g.edit_ticket(&second), g.edit_ticket(&other));
        assert!(!g.is_latest_edit(&first, a), "the same message was edited again after it");
        assert!(g.is_latest_edit(&second, b));
        assert!(g.is_latest_edit(&other, c), "another message keeps its own");
        g.edit_settled(&first, a);
        assert!(g.is_latest_edit(&second, b), "settling a stale one changes nothing");
        g.edit_settled(&second, b);
        assert!(!g.is_latest_edit(&first, a), "still stale once the latest is done");
        assert_eq!(g.edits().len(), 1, "the settled latest is cleared — the table does not grow");
        let later = g.edit_ticket(&second);
        assert!(later > b && g.is_latest_edit(&second, later), "a later edit gets a fresh, larger number");
    }

    /// 審查第 2 輪 ⑦：編譯途中 kage 自己重啟——開機看得出這一次還在編，門開著、不記
    /// 「新行程起來了」，下指令那則訊息還在（接回監看要回覆它）；之後編好照常關門。
    /// 舊版寫的紀錄（沒有那則訊息）照舊當成重啟回來。
    #[test]
    fn a_crash_during_the_build_comes_back_still_building() {
        let (d, g) = gate();
        let rec = g.begin_build("owner", t(1, 0, 0)).unwrap();
        g.update(|r| r.asked_in = Some(text_message(-1, 30, 2, "/deploy")));
        let next = RestartGate::new(d.path().join(DIR_REL));
        let resumed = next.resume_after_boot(t(1, 2, 0)).expect("the build is still on");
        assert!(resumed.building);
        assert!(!next.is_holding(), "the door stays open while it compiles");
        assert!(next.in_progress(), "but jobs still wait for the restart");
        assert_eq!(resumed.record.id, rec.id, "the same deploy, so its build result is still taken");
        assert!(resumed.record.at(Phase::Started).is_none(), "nothing has restarted on purpose yet");
        assert_eq!(resumed.record.asked_in.as_ref().map(|m| m.id.0), Some(30), "where to report back");
        assert!(next.close_door(t(1, 5, 0)).is_some(), "once built it closes the door as usual");
        assert!(next.is_holding());

        let (d2, old) = gate();
        old.begin_build("owner", t(1, 0, 0)).unwrap();
        let next = RestartGate::new(d2.path().join(DIR_REL));
        let resumed = next.resume_after_boot(t(1, 2, 0)).unwrap();
        assert!(!resumed.building, "a record with nowhere to report back resumes the old way");
        assert!(next.is_holding());
    }

    #[test]
    fn a_cancelled_restart_hands_back_the_list_and_opens_the_door() {
        let (_d, g) = gate();
        g.begin(RestartKind::Deploy, "owner", t(1, 0, 0)).unwrap();
        g.try_hold(HeldUpdate::Message(text_message(-1, 1, 2, "等")), t(1, 0, 1));
        let (rec, held) = g.cancel("編譯失敗", t(1, 3, 0)).unwrap();
        assert_eq!(held.len(), 1);
        assert_eq!(rec.held, 1);
        assert!(rec.at(Phase::Cancelled).is_some());
        assert_eq!(rec.errors, vec!["編譯失敗".to_string()]);
        assert!(!g.is_holding());
        assert_eq!(g.history().len(), 1);
        assert!(g.current().is_none());
        assert!(g.begin(RestartKind::Restart, "owner", t(1, 4, 0)).is_ok(), "a new one may start");
    }

    #[test]
    fn a_redelivered_restart_command_is_not_a_new_restart() {
        let last = RestartRecord::new(RestartKind::Restart, "owner", t(1, 0, 0) + chrono::Duration::milliseconds(400));
        let hist = vec![last];
        assert!(already_handled(&hist, t(1, 0, 0)), "the same command, sent before it was handled");
        assert!(!already_handled(&hist, t(1, 5, 0)), "a later command is a new restart");
        assert!(!already_handled(&[], t(1, 0, 0)), "no history, nothing handled");
    }

    #[test]
    fn a_phase_keeps_its_first_time() {
        let mut r = RestartRecord::new(RestartKind::Restart, "owner", t(1, 0, 0));
        r.mark(Phase::Stopping, t(1, 1, 0));
        r.mark(Phase::Stopping, t(1, 9, 0));
        assert_eq!(r.at(Phase::Stopping), Some(t(1, 1, 0)));
    }

    fn done(kind: RestartKind, build: Option<i64>, down: i64) -> RestartRecord {
        let mut r = RestartRecord::new(kind, "owner", t(1, 0, 0));
        if let Some(b) = build {
            r.mark(Phase::BuildStarted, t(1, 0, 0));
            r.mark(Phase::BuildDone, t(1, 0, 0) + chrono::Duration::seconds(b));
        }
        r.mark(Phase::Stopping, t(2, 0, 0));
        r.mark(Phase::Started, t(2, 0, 0) + chrono::Duration::seconds(down));
        r
    }

    #[test]
    fn no_history_means_no_estimate() {
        assert_eq!(estimate(&[], RestartKind::Restart), None);
        assert_eq!(
            estimate(&[done(RestartKind::Restart, None, 8)], RestartKind::Deploy),
            None,
            "a deploy needs a build time it has never measured"
        );
    }

    #[test]
    fn the_estimate_is_the_median_of_the_recent_runs() {
        let hist = vec![
            done(RestartKind::Deploy, Some(900), 100), // old: outside the window
            done(RestartKind::Restart, None, 9),
            done(RestartKind::Deploy, Some(300), 11),
            done(RestartKind::Restart, None, 7),
            done(RestartKind::Deploy, Some(320), 30),
            done(RestartKind::Restart, None, 10),
        ];
        let r = estimate(&hist, RestartKind::Restart).unwrap();
        assert_eq!(r.down_secs, 10, "median of 9, 11, 7, 30, 10");
        assert_eq!(r.build_secs, 0);
        assert_eq!(r.samples, 5);
        let d = estimate(&hist, RestartKind::Deploy).unwrap();
        assert_eq!(d.build_secs, 320, "median of 900, 300, 320");
        assert_eq!(d.total_secs(), 330);
    }

    #[test]
    fn only_the_restart_controls_and_running_turn_buttons_pass() {
        assert!(message_passes("/restart"));
        assert!(message_passes("/deploy"));
        assert!(!message_passes("幫我查一下"));
        assert!(message_passes("/joblist"), "/joblist only reads, and its top line says who we wait for");
        for data in ["turn:go:7", "turn:stop:7", "appr:000000001:aa", "rst_force", "dep_force"] {
            assert!(callback_passes(data), "{data} must reach the running turn / the control");
        }
        for data in ["cal+:3", "jp+:1", "xfer:9", "mm:done"] {
            assert!(!callback_passes(data), "{data} waits for the restart");
        }
    }

    /// 審查第 2 輪 ⑥：選單按鈕不排隊（排到重啟後多半逾時、動作不做），當場說明；
    /// 判斷跟選單本身的解析一致。其他按鈕照舊排隊。
    #[test]
    fn a_menu_press_is_refused_on_the_spot_not_held() {
        let data = crate::bot::menu::MenuCallback { invoker: 4242, key: "早報".into() }.to_data();
        assert_eq!(callback_refused(&data), Some(MENU_REFUSED_TOAST));
        assert!(MENU_REFUSED_TOAST.contains("/menu"), "say how to get it back");
        assert_eq!(callback_refused("xfer:000000001"), Some(XFER_REFUSED_TOAST));
        for data in ["cal+:3", "jp+:1", "menu:", "menu:x:k", "mm:done"] {
            assert_eq!(callback_refused(data), None, "{data} is held as before");
        }
    }

    #[test]
    fn stale_entries_are_recognised() {
        let e = HeldEntry {
            held_at: t(1, 0, 0),
            update: HeldUpdate::Callback(callback("q", "cal+:1")),
        };
        assert!(!e.is_stale(t(1, 0, 0) + chrono::Duration::hours(23)));
        assert!(e.is_stale(t(1, 0, 0) + chrono::Duration::hours(25)));
    }

    #[test]
    fn notices_name_the_main_agent_and_the_times() {
        let tz = tz();
        let p = preparing_text(RestartKind::Restart, None, &tz);
        assert!(p.contains("準備重啟") && p.contains("還沒有估計"), "{p}");
        let p = preparing_text(RestartKind::Deploy, Some(t(2, 10, 0)), &tz);
        assert!(p.contains("準備重新建置") && p.contains("預計 10:10 前恢復"), "{p}");
        let b = building_text(None, &tz);
        assert!(b.contains("照常服務"), "{b}");
        let d = done_text(RestartKind::Restart, t(1, 0, 0), t(1, 3, 0), "主控台", &tz);
        assert!(d.contains("已重啟完畢（09:00–09:03）") && d.contains("「主控台」"), "{d}");
        let c = cancelled_text(RestartKind::Deploy, "編譯失敗");
        assert!(c.contains("沒有重新建置") && c.contains("編譯失敗"), "{c}");
    }

    fn deferred(name: &str, due: DateTime<Utc>) -> DeferredJob {
        DeferredJob { name: name.into(), agent: "fixture".into(), due_at: due }
    }

    #[test]
    fn a_deploy_builds_with_the_door_open_then_closes_it() {
        let (_d, g) = gate();
        let rec = g.begin_build("owner", t(1, 0, 0)).unwrap();
        assert_eq!(rec.kind, RestartKind::Deploy);
        assert_eq!(rec.at(Phase::BuildStarted), Some(t(1, 0, 0)));
        assert!(g.in_progress(), "the deploy is under way");
        assert!(!g.is_holding(), "while compiling, messages are handled as usual");
        assert!(!g.try_hold(HeldUpdate::Message(text_message(-1, 1, 2, "嗨")), t(1, 0, 5)));
        assert!(
            matches!(g.begin(RestartKind::Restart, "owner", t(1, 1, 0)), Err(BeginError::AlreadyInProgress(_))),
            "a /restart during the build joins the deploy instead of starting over"
        );
        let closed = g.close_door(t(1, 5, 0)).unwrap();
        assert_eq!(closed.build_secs(), Some(300));
        assert!(g.is_holding(), "built: from now on updates wait");
        assert!(g.try_hold(HeldUpdate::Message(text_message(-1, 2, 2, "嗨")), t(1, 5, 1)));
    }

    #[test]
    fn a_cancelled_build_opens_everything_again() {
        let (_d, g) = gate();
        g.begin_build("owner", t(1, 0, 0)).unwrap();
        let (rec, held) = g.cancel("cargo build 失敗", t(1, 4, 0)).unwrap();
        assert!(held.is_empty());
        assert_eq!(rec.errors, vec!["cargo build 失敗".to_string()]);
        assert!(!g.in_progress() && !g.is_holding());
        assert_eq!(g.history().len(), 1, "a cancelled run is still on the record");
    }

    fn write_signal(g: &RestartGate, body: &str) {
        std::fs::create_dir_all(g.dir()).unwrap();
        std::fs::write(g.dir().join(BUILD_DONE_FILE), body).unwrap();
    }

    #[test]
    fn the_build_result_is_taken_once_and_only_for_this_deploy() {
        let (_d, g) = gate();
        write_signal(&g, "id=deploy-1\nstatus=ok\nrev=abc1234\nreason=\n");
        let sig = g.take_build_signal("deploy-1").expect("taken");
        assert!(sig.ok && sig.rev == "abc1234", "{sig:?}");
        assert!(!g.dir().join(BUILD_DONE_FILE).exists(), "the script sees the file gone = kage took over");
        assert!(g.dir().join(BUILD_TAKEN_FILE).exists());
        assert!(g.take_build_signal("deploy-1").is_none(), "only once");

        write_signal(&g, "id=deploy-0\nstatus=ok\nrev=old\nreason=\n");
        assert!(g.take_build_signal("deploy-1").is_none(), "a result left by another deploy does not count");

        write_signal(&g, "id=deploy-1\nstatus=failed\nrev=\nreason=cargo build 失敗\n");
        let sig = g.take_build_signal("deploy-1").expect("taken");
        assert!(!sig.ok && sig.reason == "cargo build 失敗", "{sig:?}");

        g.clear_build_signal();
        write_signal(&g, "status=ok\n");
        assert!(g.take_build_signal("deploy-1").is_none(), "no id: not guessed");
        assert!(parse_build_signal("id=x\nstatus=maybe\n").is_none(), "unknown status: not guessed");
    }

    /// Review ⑤：上一個行程把結果領走（改名）後、記下「編好了」之前當掉——
    /// 部署腳本看到被領走就結束了，不會再寫。開機接回監看時讀得到領走的那一份
    /// （id 要符），只讀、不改名也不刪。
    #[test]
    fn a_build_result_taken_before_a_crash_is_found_again_after_boot() {
        let (_d, g) = gate();
        write_signal(&g, "id=deploy-1\nstatus=ok\nrev=abc1234\nreason=\n");
        assert!(g.take_build_signal("deploy-1").is_some());
        let next = RestartGate::new(g.dir().to_path_buf());
        assert!(next.take_build_signal("deploy-1").is_none(), "build.done is gone");
        let sig = next.taken_build_signal("deploy-1").expect("the taken one is still there");
        assert!(sig.ok && sig.rev == "abc1234", "{sig:?}");
        assert!(next.taken_build_signal("deploy-1").is_some(), "reading it does not use it up");
        assert!(next.taken_build_signal("deploy-2").is_none(), "another deploy's result does not count");
        next.clear_build_signal();
        assert!(next.taken_build_signal("deploy-1").is_none(), "nothing taken: nothing found");
    }

    #[test]
    fn the_handoff_files_match_the_deploy_script() {
        let (_d, g) = gate();
        g.write_handoff_pid(4321).unwrap();
        assert_eq!(std::fs::read_to_string(g.dir().join(HANDOFF_PID_FILE)).unwrap(), "4321\n");
        // 兩邊各寫各的協定會悄悄脫鉤：腳本找的檔名必須就是這裡寫的。
        let lib: String = include_str!("../../scripts/lib/deploy-handoff.sh")
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n");
        for needle in [
            format!("/{DIR_REL}\""),
            format!("/{HANDOFF_PID_FILE}\""),
            format!("/{BUILD_DONE_FILE}\""),
            "id=%s".to_string(),
            "status=%s".to_string(),
            "rev=%s".to_string(),
            "reason=%s".to_string(),
        ] {
            assert!(lib.contains(&needle), "deploy-handoff.sh lost {needle}");
        }
        assert!(
            lib.contains("[ -e \"$d/build.done\" ] || return 0"),
            "the script must treat the file disappearing (kage renamed it) as the hand-off"
        );
    }

    #[test]
    fn deferred_jobs_are_announced_once_and_only_when_late() {
        let (_d, g) = gate();
        g.note_deferred(vec![deferred("a", t(1, 0, 0))]);
        assert!(g.take_catchup("a", t(1, 5, 0)).is_none(), "nothing in progress: nothing noted");
        g.begin(RestartKind::Restart, "owner", t(0, 59, 0)).unwrap();
        g.note_deferred(vec![deferred("a", t(1, 0, 0)), deferred("b", t(1, 2, 0))]);
        g.note_deferred(vec![deferred("a", t(1, 0, 0))]);
        assert_eq!(g.current().unwrap().deferred_jobs.len(), 2, "same job noted once");

        let c = g.take_catchup("a", t(1, 3, 0)).expect("a ran three minutes late");
        assert_eq!(c.job.due_at, t(1, 0, 0));
        assert_eq!(c.kind, RestartKind::Restart);
        assert!(g.take_catchup("a", t(1, 4, 0)).is_none(), "announced once");
        assert!(g.take_catchup("b", t(1, 2, 30)).is_none(), "on time is not a catch-up");
        assert!(g.take_catchup("b", t(1, 9, 0)).is_none(), "and it is gone after that");
        let log = std::fs::read_to_string(g.dir().join(CATCHUP_LOG_FILE)).unwrap();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains("\"name\":\"a\""), "{log}");
    }

    #[test]
    fn old_catch_up_entries_are_dropped() {
        let (_d, g) = gate();
        g.begin(RestartKind::Restart, "owner", t(1, 0, 0)).unwrap();
        g.note_deferred(vec![deferred("gone", t(1, 0, 0)), deferred("kept", t(1, 1, 0))]);
        let later = t(1, 0, 0) + chrono::Duration::hours(49);
        assert!(g.take_catchup("other", later).is_none());
        let left = std::fs::read_to_string(g.dir().join(CATCHUP_FILE)).unwrap_or_default();
        assert!(!left.contains("\"gone\"") && !left.contains("\"kept\""), "both are past the keep window: {left}");
    }

    #[test]
    fn the_lookahead_uses_the_estimate_or_a_first_guess() {
        let now = t(1, 0, 0);
        let est = Estimate { build_secs: 240, down_secs: 30, samples: 3 };
        assert_eq!(
            lookahead_until(RestartKind::Deploy, Some(est), now),
            now + chrono::Duration::seconds(270 + LOOKAHEAD_BUFFER_SECS)
        );
        assert_eq!(
            lookahead_until(RestartKind::Deploy, None, now),
            now + chrono::Duration::seconds(FIRST_GUESS_DEPLOY_SECS + LOOKAHEAD_BUFFER_SECS)
        );
        assert_eq!(
            lookahead_until(RestartKind::Restart, None, now),
            now + chrono::Duration::seconds(FIRST_GUESS_RESTART_SECS + LOOKAHEAD_BUFFER_SECS)
        );
    }

    #[test]
    fn a_stale_entry_is_explained_where_it_was_sent() {
        let e = HeldEntry { held_at: t(1, 0, 0), update: HeldUpdate::Message(text_message(-5, 77, 9, "嗨")) };
        assert_eq!(e.reply_target(), Some((-5, Some(9), 77)));
        let bare = HeldEntry { held_at: t(1, 0, 0), update: HeldUpdate::Callback(callback("q", "cal+:1")) };
        assert_eq!(bare.reply_target(), None, "a button without its message has nowhere to explain");
        let note = stale_note(t(1, 0, 0), t(1, 0, 0) + chrono::Duration::hours(26), &tz());
        assert!(note.contains("01/02 09:00") && note.contains("26 小時"), "{note}");
    }

    #[test]
    fn the_status_lines_say_what_is_happening() {
        let tz = tz();
        let rec = RestartRecord::new(RestartKind::Deploy, "owner", t(1, 0, 0));
        assert!(joblist_line(&rec, false, 0).contains("正在重新建置"));
        assert!(joblist_line(&rec, true, 2).contains("還在等 2 個回合"));
        let rec = RestartRecord::new(RestartKind::Restart, "owner", t(1, 0, 0));
        assert!(joblist_line(&rec, true, 0).contains("準備重啟中：沒有在等的回合"));
        let b = built_text("abc1234", Some(t(2, 1, 0)), &tz);
        assert!(b.contains("新版編好了（abc1234）") && b.contains("預計 10:01 前恢復"), "{b}");
        let c = CatchUp { restart_id: "r".into(), kind: RestartKind::Deploy, job: deferred("a", t(1, 30, 0)) };
        let line = catch_up_text(&c, &tz);
        assert!(line.contains("原定 09:30") && line.contains("重新建置"), "{line}");
    }

    /// 審查第 1 輪 ①：重放期間進來的，交給 handler 前一定有一份在磁碟上。
    #[test]
    fn updates_arriving_during_replay_stay_on_disk_until_the_door_opens() {
        let (_d, g) = gate();
        g.begin(RestartKind::Restart, "owner", t(1, 0, 0)).unwrap();
        g.prepare_stop(vec![], t(1, 0, 10));
        let after = RestartGate::new(g.dir().to_path_buf());
        after.resume_after_boot(t(1, 0, 30)).unwrap();
        assert!(after.try_hold(HeldUpdate::Message(text_message(-1, 9, 2, "停機時送的")), t(1, 0, 31)));
        let batch = after.next_batch(t(1, 0, 32));
        assert_eq!(batch.len(), 1);
        // 這時行程被殺：下一個行程要找得到它。
        let again = RestartGate::new(g.dir().to_path_buf());
        let resumed = again.resume_after_boot(t(1, 1, 0)).expect("still mid-restart");
        assert_eq!(resumed.held.len(), 1, "the update handed out during replay survives a crash");
    }

    /// 審查第 1 輪 ②：開機接回時先寫好副本才刪來源——副本寫不進去，清單就留在原地。
    #[test]
    fn resuming_keeps_the_list_on_disk_when_no_copy_could_be_made() {
        let (_d, g) = gate();
        g.begin(RestartKind::Restart, "owner", t(1, 0, 0)).unwrap();
        assert!(g.try_hold(HeldUpdate::Message(text_message(-1, 1, 2, "一")), t(1, 0, 1)));
        g.prepare_stop(vec![], t(1, 0, 10));
        // 重放副本的暫存檔名被一個資料夾佔住：副本寫不出來。
        let squat = g.dir().join(format!("{REPLAY_FILE}.tmp"));
        std::fs::create_dir_all(&squat).unwrap();
        let after = RestartGate::new(g.dir().to_path_buf());
        assert_eq!(after.resume_after_boot(t(1, 0, 30)).unwrap().held.len(), 1);
        assert!(g.dir().join(HELD_FILE).exists(), "no copy on disk → the source must stay");
        std::fs::remove_dir(&squat).unwrap();
        let again = RestartGate::new(g.dir().to_path_buf());
        assert_eq!(again.resume_after_boot(t(1, 1, 0)).unwrap().held.len(), 1, "the next boot still finds it");
    }

    /// 審查第 1 輪 ⑧：正式啟動時排程和訊息入口拿的是同一個閘門。
    #[test]
    fn main_wires_one_gate_into_both_the_scheduler_and_the_entry_points() {
        let main: String = include_str!("../main.rs")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(main.contains(&[".with_restart_", "gate(restart_gate)"].concat()), "the scheduler gets the gate");
        assert!(main.contains(&["restart_gate: ", "restart_gate.clone(),"].concat()), "the entry points get the same gate");
    }

    /// 審查第 2 輪 ③：開機先把等待清單接回來（門關著），才啟動排程和工作清單，
    /// 免得到期排程或派工搶在排隊的訊息前面；接回來的交給 run_teloxide 重放。
    #[test]
    fn main_takes_the_list_back_before_the_scheduler_starts() {
        let main: String = include_str!("../main.rs")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let resume = main
            .find(&["let resumed = services.restart_gate.", "resume_after_boot("].concat())
            .expect("main resumes the gate");
        let worklists = main.find(&["scheduler.", "resume_worklists().await"].concat()).expect("work lists resume");
        let run = main.find(&["tokio::spawn(", "scheduler.run())"].concat()).expect("scheduler starts");
        assert!(resume < worklists && resume < run, "the door is shut before either can start anything");
        assert!(main.contains(&["run_teloxide(bot, services, ", "resumed).await"].concat()), "the list reaches the replay");
    }

    /// 審查第 1 輪 ③⑥：交給處理流程、還沒做完的事要登記到做完為止（guard 丟掉
    /// 才移除），排空判定才看得到還沒登記成回合的更新和工作清單正在做的那一項。
    #[test]
    fn work_stays_registered_until_its_guard_is_dropped() {
        let (_d, g) = gate();
        assert!(g.work().is_empty());
        let update = g.start_work(Work::Update, t(1, 0, 0));
        let item = g.start_work(Work::Worklist("清單甲".into()), t(1, 0, 5));
        assert_eq!(g.work().len(), 2);
        assert_eq!(g.updates_in_progress(), 1, "only the update counts as an update");
        drop(update);
        assert_eq!(g.updates_in_progress(), 0);
        assert_eq!(g.work(), vec![(Work::Worklist("清單甲".into()), t(1, 0, 5))]);
        let clone = g.clone();
        drop(item);
        assert!(clone.work().is_empty(), "every clone of the gate sees the same list");
    }

    /// 等待清單裡只列得出名字的：工作清單（名字＋做了幾分鐘）；剛收到的更新另外算。
    #[test]
    fn worklists_in_progress_are_listed_by_name_and_minutes() {
        let work = vec![
            (Work::Update, t(1, 0, 0)),
            (Work::Worklist("清單甲".into()), t(1, 0, 0)),
        ];
        assert_eq!(worklists_in_progress(&work, t(1, 12, 30)), vec![("工作清單「清單甲」".to_string(), 12)]);
        assert!(worklists_in_progress(&[(Work::Update, t(1, 0, 0))], t(1, 5, 0)).is_empty());
    }

    /// `/restart`、`/deploy` 本身不算「還在處理」：重啟就是它們發起的，算進去就會
    /// 等到自己。其他（含 `/joblist`、沒有文字的）都算。
    #[test]
    fn only_the_restart_commands_themselves_are_not_counted_as_work() {
        assert!(!update_counts_as_work(Some("/restart")));
        assert!(!update_counts_as_work(Some("/deploy")));
        assert!(update_counts_as_work(Some("/joblist")));
        assert!(update_counts_as_work(Some("幫我查一下")));
        assert!(update_counts_as_work(None), "photos, stickers, edits without text still count");
    }

    /// 審查第 1 輪 ④：轉送按鈕的內容只在記憶體裡，排到重啟後就找不回來——
    /// 準備重啟中不排隊，直接照實說。其他按鈕不受影響。
    #[test]
    fn a_transfer_press_is_refused_instead_of_held() {
        let why = callback_refused("xfer:000000001").expect("a transfer press is refused while restarting");
        assert!(why.contains("重啟") && why.contains("再"), "say why and what to do: {why}");
        for data in ["cal+:3", "jp+:1", "turn:go:7", "appr:000000001:aa", "rst_force", "mm:done"] {
            assert!(callback_refused(data).is_none(), "{data} is not refused");
        }
    }
}
