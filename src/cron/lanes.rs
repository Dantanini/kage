
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};

use tokio::sync::{Mutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};

pub const MAX_MODEL_TURNS: u32 = 2;

/// 一次觸發走哪條跑道。由 job 種類決定，見 `CronScheduler::lane_for`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    /// 不等任何人（say=、工作清單啟動）。
    Free,
    /// 一般模型回合：先排同 agent 的隊，再拿一個全域名額。
    Model,
    /// 拿走全部名額（夜間維護）。
    Exclusive,
}

/// 進了跑道的憑證；drop 時依序放掉名額與 agent 鎖。
pub struct LanePass {
    _permit: Option<OwnedSemaphorePermit>,
    _agent: Option<OwnedMutexGuard<()>>,
}

/// 跑道本體；`CronScheduler` 一份。
pub struct FireLanes {
    cap: u32,
    global: Arc<Semaphore>,
    agents: std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>,
    in_flight: FlyingBoard,
}

/// One job in flight. Agent and title are captured at take-off, so editing
/// or removing the job while it runs cannot move or hide a running turn.
#[derive(Debug, Clone, PartialEq)]
pub struct Flight {
    pub(crate) job_id: Option<u32>,
    /// When the job took off (before waiting for its lane).
    pub took_off: DateTime<Utc>,
    /// When it got its lane and began; `None` while it waits.
    pub started: Option<DateTime<Utc>>,
    /// Agent the turn runs as.
    pub agent: String,
    /// Human title of the job.
    pub title: String,
}

/// Where a conflicting launch is in the shared lanes.
#[derive(Debug, Eq, PartialEq)]
pub enum FlightConflict {
    /// The existing trigger is waiting for its lane.
    Queued,
    /// The existing trigger has begun execution.
    Running,
}

/// Jobs in flight, keyed by job name. Cheap to clone; clones share the same
/// board, so the scheduler and the `/joblist` view see one list.
#[derive(Clone, Default)]
pub struct FlyingBoard(Arc<std::sync::Mutex<HashMap<String, Flight>>>);

impl FlyingBoard {
    /// Every job in flight.
    pub fn snapshot(&self) -> Vec<(String, Flight)> {
        let map = self.0.lock().unwrap_or_else(|p| p.into_inner());
        map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }
}

impl Default for FireLanes {
    fn default() -> Self {
        Self::with_cap(MAX_MODEL_TURNS)
    }
}

impl FireLanes {
    /// 指定全域名額（測試用；正式用 [`Default`]＝[`MAX_MODEL_TURNS`]）。
    pub fn with_cap(cap: u32) -> Self {
        Self {
            cap,
            global: Arc::new(Semaphore::new(cap as usize)),
            agents: std::sync::Mutex::new(HashMap::new()),
            in_flight: FlyingBoard::default(),
        }
    }

    /// 全域模型回合名額。
    pub fn cap(&self) -> u32 {
        self.cap
    }

    /// Lanes whose in-flight board is shared with the caller.
    pub fn sharing(board: FlyingBoard) -> Self {
        let mut lanes = Self::with_cap(MAX_MODEL_TURNS);
        lanes.in_flight = board;
        lanes
    }

    fn agent_lock(&self, agent: &str) -> Arc<Mutex<()>> {
        let mut map = self.agents.lock().unwrap_or_else(|p| p.into_inner());
        map.entry(agent.to_string()).or_default().clone()
    }

    /// 等到輪到這次觸發。先排 agent 的隊再拿全域名額——等同 agent 的人
    /// 不會白佔一個名額；名額只在 agent 鎖之後拿，不會互等成死結。
    pub async fn enter(&self, lane: Lane, agent: &str) -> LanePass {
        match lane {
            Lane::Free => LanePass { _permit: None, _agent: None },
            Lane::Model => {
                let guard = self.agent_lock(agent).lock_owned().await;
                let permit = self.global.clone().acquire_owned().await.expect("semaphore never closed");
                LanePass { _permit: Some(permit), _agent: Some(guard) }
            }
            Lane::Exclusive => {
                let guard = self.agent_lock(agent).lock_owned().await;
                let permit = self
                    .global
                    .clone()
                    .acquire_many_owned(self.cap)
                    .await
                    .expect("semaphore never closed");
                LanePass { _permit: Some(permit), _agent: Some(guard) }
            }
        }
    }

    /// Claim a job before it queues. Its id still identifies it after a rename.
    /// Dropping the guard releases the claim.
    pub fn take_off(
        &self,
        job: &str,
        job_id: Option<u32>,
        agent: &str,
        title: &str,
    ) -> Result<InFlight, FlightConflict> {
        let mut map = self.in_flight.0.lock().unwrap_or_else(|p| p.into_inner());
        let existing = map.get(job).or_else(|| {
            job_id.and_then(|id| map.values().find(|flight| flight.job_id == Some(id)))
        });
        if let Some(flight) = existing {
            return Err(if flight.started.is_some() { FlightConflict::Running } else { FlightConflict::Queued });
        }
        let flight = Flight { job_id, took_off: Utc::now(), started: None, agent: agent.to_string(), title: title.to_string() };
        map.insert(job.to_string(), flight);
        Ok(InFlight { board: self.in_flight.clone(), job: job.to_string() })
    }

    /// 有排程回合在飛（排隊中或正在跑）的 agent——`wait=idle:` 看這個。
    pub fn busy_agents(&self) -> HashSet<String> {
        let map = self.in_flight.0.lock().unwrap_or_else(|p| p.into_inner());
        map.values().map(|f| f.agent.clone()).collect()
    }

    /// 目前飛行中的 job 名稱（迴圈挑下一個時跳過）。
    pub fn flying(&self) -> HashSet<String> {
        self.in_flight.0.lock().unwrap_or_else(|p| p.into_inner()).keys().cloned().collect()
    }

    /// Include renamed entries when excluding the jobs already on the board.
    pub fn flying_ids(&self) -> HashSet<u32> {
        self.in_flight.0.lock().unwrap_or_else(|p| p.into_inner())
            .values().filter_map(|f| f.job_id).collect()
    }
}

/// 飛行中登記；drop 時除名。
pub struct InFlight {
    board: FlyingBoard,
    job: String,
}

impl InFlight {
    /// The job got its lane: from now on it is running, not queued. Kept on
    /// the board itself, so removing the job from the schedule mid-turn does
    /// not turn a running turn back into a queued one.
    pub fn mark_started(&self) {
        let mut map = self.board.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(f) = map.get_mut(&self.job) {
            f.started = Some(Utc::now());
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.board.0.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.job);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    const SHORT: Duration = Duration::from_millis(100);

    #[tokio::test]
    async fn the_same_agent_waits_for_its_previous_turn() {
        let lanes = FireLanes::with_cap(2);
        let first = lanes.enter(Lane::Model, "總管").await;
        assert!(timeout(SHORT, lanes.enter(Lane::Model, "總管")).await.is_err(), "同一個 agent 要排隊");
        drop(first);
        assert!(timeout(SHORT, lanes.enter(Lane::Model, "總管")).await.is_ok(), "前一個結束就輪到");
    }

    #[tokio::test]
    async fn another_agent_does_not_wait() {
        let lanes = FireLanes::with_cap(2);
        let _other = lanes.enter(Lane::Model, "故事編輯室").await;
        assert!(timeout(SHORT, lanes.enter(Lane::Model, "總管")).await.is_ok(), "別的 agent 不該被拖");
    }

    #[tokio::test]
    async fn at_most_cap_model_turns_run_at_once() {
        let lanes = FireLanes::with_cap(2);
        let _a = lanes.enter(Lane::Model, "a").await;
        let b = lanes.enter(Lane::Model, "b").await;
        assert!(timeout(SHORT, lanes.enter(Lane::Model, "c")).await.is_err(), "第三個要等名額");
        drop(b);
        assert!(timeout(SHORT, lanes.enter(Lane::Model, "c")).await.is_ok());
    }

    #[tokio::test]
    async fn the_default_cap_is_two() {
        let lanes = FireLanes::default();
        let _a = lanes.enter(Lane::Model, "a").await;
        let _b = lanes.enter(Lane::Model, "b").await;
        assert!(timeout(SHORT, lanes.enter(Lane::Model, "c")).await.is_err());
    }

    #[tokio::test]
    async fn a_free_fire_never_waits() {
        let lanes = FireLanes::with_cap(1);
        let _busy = lanes.enter(Lane::Model, "健康").await;
        assert!(timeout(SHORT, lanes.enter(Lane::Free, "健康")).await.is_ok(), "say= 不排隊");
        let _excl = timeout(SHORT, lanes.enter(Lane::Free, "x")).await.unwrap();
    }

    #[tokio::test]
    async fn maintenance_runs_alone() {
        let lanes = FireLanes::with_cap(2);
        let a = lanes.enter(Lane::Model, "財務").await;
        assert!(timeout(SHORT, lanes.enter(Lane::Exclusive, "總管")).await.is_err(), "有人在跑就等");
        drop(a);
        let m = timeout(SHORT, lanes.enter(Lane::Exclusive, "總管")).await.expect("沒人時要拿得到");
        assert!(timeout(SHORT, lanes.enter(Lane::Model, "旅遊")).await.is_err(), "維護時別人要等");
        drop(m);
        assert!(timeout(SHORT, lanes.enter(Lane::Model, "旅遊")).await.is_ok());
    }

    #[test]
    fn a_job_in_flight_cannot_take_off_twice_and_lands_on_drop() {
        let lanes = FireLanes::default();
        let g = lanes.take_off("夜班接力", None, "總管", "夜班").expect("第一次可以");
        assert!(lanes.take_off("夜班接力", None, "總管", "夜班").is_err(), "飛行中不可重複");
        assert!(lanes.flying().contains("夜班接力"));
        drop(g);
        assert!(!lanes.flying().contains("夜班接力"));
        assert!(lanes.take_off("夜班接力", None, "總管", "夜班").is_ok());
    }

    #[test]
    fn take_off_is_visible_on_the_board_with_its_time_and_gone_after_landing() {
        let lanes = FireLanes::default();
        let board = lanes.in_flight.clone();
        let before = Utc::now();
        let g = lanes.take_off("夜班接力", None, "總管", "夜班").unwrap();
        let snap = board.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].0, "夜班接力");
        assert!(snap[0].1.took_off >= before && snap[0].1.took_off <= Utc::now());
        assert_eq!((snap[0].1.agent.as_str(), snap[0].1.title.as_str()), ("總管", "夜班"));
        assert_eq!(snap[0].1.started, None, "queued until it gets its lane");
        g.mark_started();
        let started = board.snapshot()[0].1.started.expect("marked started");
        assert!(started >= snap[0].1.took_off);
        drop(g);
        assert!(board.snapshot().is_empty());
    }

    #[test]
    fn busy_agents_are_the_agents_with_a_flight_queued_or_running() {
        let lanes = FireLanes::default();
        assert!(lanes.busy_agents().is_empty());
        let queued = lanes.take_off("a1", None, "寫手", "排隊中").unwrap();
        let running = lanes.take_off("b1", None, "讀者", "跑著").unwrap();
        running.mark_started();
        let busy = lanes.busy_agents();
        assert!(busy.contains("寫手") && busy.contains("讀者") && busy.len() == 2, "{busy:?}");
        drop(queued);
        assert!(!lanes.busy_agents().contains("寫手"), "落地就不算忙");
    }

    #[test]
    fn a_shared_board_shows_what_the_lanes_launch() {
        let board = FlyingBoard::default();
        let lanes = FireLanes::sharing(board.clone());
        let _g = lanes.take_off("共用", None, "總管", "共用").unwrap();
        assert!(board.snapshot().iter().any(|(n, _)| n == "共用"));
    }
}
