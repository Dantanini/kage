
use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::agents::LoadedAgent;
use crate::bot::dispatcher::AgentDispatcher;
use crate::bot::effort::EffortLevel;
use crate::bot::job_tier::{own_model, OwnModel};
use crate::config::DispatcherKind;

use super::scheduler::{resolve_dispatcher_for, DispatcherFactory, OverrideCache};

/// A pipeline job's fixed chain of stages. Presence of a `pipeline:` block on
/// a [`CronJob`](super::CronJob) flags it as a pipeline job (mutually
/// exclusive with `maintenance` / `notify_only`; validated at load time).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PipelineSpec {
    /// Ordered chain — kage drives these one at a time. Must be non-empty
    /// (validated at load).
    pub stages: Vec<PipelineStage>,
}

/// One stage of a pipeline. Only `prompt` is required; `dispatcher`/`model`
/// select the stage's backend (both must be set to leave the router — a
/// half-spec falls back to the job agent's own model), and `effort` overrides
/// the tier for this stage.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PipelineStage {
    /// Backend for this stage. `None` (or a lone `dispatcher`/`model`) →
    /// route through the job agent's configured dispatcher/model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatcher: Option<DispatcherKind>,
    /// Model id/alias for this stage — or the special value `latest` (see
    /// [`crate::bot::model_catalog::resolve_model_field`]). Consumed together
    /// with `dispatcher`. `same` = the job agent's own model, as when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Per-stage effort tier (1..=5). Absent → the job's effort, then the
    /// scheduler default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<u8>,
    /// The instruction for this stage. Required.
    pub prompt: String,
}

/// Injected representation of the previous stage's output, handed to
/// [`assemble_stage_prompt`].
#[derive(Debug, Clone)]
pub struct PrevStageOutput {
    /// 1-based number of the stage that produced this output.
    pub stage_num: usize,
    /// Human model label of that stage (for the separator header).
    pub model: String,
    /// Full output text of that stage.
    pub text: String,
    /// Absolute path of that stage's brief, appended when the text is
    /// truncated so the agent can read the untruncated version.
    pub brief_path: String,
}

/// Max bytes of the previous stage's output injected inline into the next
/// stage's prompt. Past this we truncate and point the agent at the brief.
pub const MAX_INJECT_BYTES: usize = 16 * 1024;

/// Assemble a stage's dispatch prompt. Pure — no I/O — so the injection +
/// truncation contract is unit-tested directly.
///
/// Stage 1 (`prev` is `None`) → the stage prompt verbatim. Later stages get
/// the stage prompt, then a separator naming the source stage + model, then
/// the previous output (truncated on a char boundary past [`MAX_INJECT_BYTES`]
/// with the brief path appended).
pub fn assemble_stage_prompt(stage_prompt: &str, prev: Option<&PrevStageOutput>) -> String {
    assemble_stage_prompt_at(stage_prompt, prev, chrono::Utc::now())
}

pub fn assemble_stage_prompt_at(
    stage_prompt: &str,
    prev: Option<&PrevStageOutput>,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let head = crate::bot::queue::now_line(now);
    let Some(prev) = prev else {
        return format!("{head}{stage_prompt}");
    };
    let header = format!(
        "\n\n=== 上一階段（stage {}，{}）輸出 ===\n",
        prev.stage_num, prev.model
    );
    let body = if prev.text.len() > MAX_INJECT_BYTES {
        let truncated = truncate_on_char_boundary(&prev.text, MAX_INJECT_BYTES);
        format!(
            "{truncated}\n\n（上一階段輸出過長已截斷；完整內容見 {}，請自行讀取後再繼續）",
            prev.brief_path
        )
    } else {
        prev.text.clone()
    };
    format!("{head}{stage_prompt}{header}{body}")
}

/// Truncate `s` to at most `max_bytes`, never splitting a UTF-8 char.
fn truncate_on_char_boundary(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Effective effort for a stage: its own valid tier, else the job's valid
/// tier, else the scheduler default. Pure so the fallback chain is testable.
pub fn stage_effort(
    stage: &PipelineStage,
    job_effort: Option<u8>,
    default: EffortLevel,
) -> EffortLevel {
    stage
        .effort
        .and_then(EffortLevel::from_u8)
        .or_else(|| job_effort.and_then(EffortLevel::from_u8))
        .unwrap_or(default)
}

/// Build the relative brief path for stage `n` (1-based) of `job_name` fired
/// at `started_tw` (Taiwan wall-clock). Mirrors the single-shot cron brief
/// path with a `-stage<N>` suffix.
pub fn stage_brief_path(
    job_name: &str,
    n: usize,
    started_tw: DateTime<FixedOffset>,
) -> String {
    let date = started_tw.format("%Y-%m-%d");
    let time = started_tw.format("%H%M");
    let safe: String = job_name
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' { c } else { '-' })
        .collect();
    crate::kokoro::repo_files::brief_rel(&date.to_string(), &format!("{time}-{safe}-stage{n}.md"))
}

/// Outcome of one executed stage — audited one row each by the scheduler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageOutcome {
    /// 1-based stage number.
    pub stage_num: usize,
    /// Model label that actually ran the stage.
    pub model: String,
    /// Whether the dispatch succeeded.
    pub ok: bool,
}

/// A stage failure that aborted the chain, with the pre-built TG report.
#[derive(Debug, Clone)]
pub struct PipelineFailure {
    /// 1-based failing stage number.
    pub stage_num: usize,
    /// Total stage count.
    pub total: usize,
    /// Model label of the failing stage.
    pub model: String,
    /// Full dispatch error (audited).
    pub error: String,
    /// Execution result derived from the dispatch error.
    pub status: super::runs::RunStatus,
    /// Ready-to-send TG failure notice (brief label + completed briefs).
    pub report: String,
}

/// Result of driving a whole pipeline chain.
#[derive(Debug, Clone)]
pub struct PipelineRun {
    /// Per executed stage (in order) — one audit row each.
    pub outcomes: Vec<StageOutcome>,
    /// Relative brief paths written by the stages that completed.
    pub completed_briefs: Vec<String>,
    /// The last stage's output + model, when the whole chain succeeded. `None`
    /// when a stage failed.
    pub final_output: Option<(String, String)>,
    /// `Some` when a stage failed and the chain was aborted.
    pub failure: Option<PipelineFailure>,
}

/// Drive `spec`'s stages in order under `agent`'s identity. For each stage:
/// resolve its dispatcher (stage `dispatcher`+`model` → dedicated backend via
/// the fire-time factory/cache, honouring the `latest` sentinel; otherwise the
/// router `fallback`), assemble its prompt from its own text + the previous
/// stage's output, dispatch ephemerally, and write the output to its brief.
/// A dispatch failure aborts the chain immediately.
///
/// No `Bot`, no audit sink — the scheduler wraps this to do the TG send + one
/// audit row per outcome, so this driver is unit-testable with a
/// `MockDispatcher` + a tempdir agent.
#[allow(clippy::too_many_arguments)]
pub async fn run_pipeline(
    spec: &PipelineSpec,
    agent: &LoadedAgent,
    job_name: &str,
    job_effort: Option<u8>,
    default_effort: EffortLevel,
    started_tw: DateTime<FixedOffset>,
    fallback: &Arc<dyn AgentDispatcher>,
    factory: Option<&DispatcherFactory>,
    cache: &OverrideCache,
) -> PipelineRun {
    let total = spec.stages.len();
    let mut outcomes: Vec<StageOutcome> = Vec::with_capacity(total);
    let mut completed_briefs: Vec<String> = Vec::new();
    let mut prev: Option<PrevStageOutput> = None;

    for (i, stage) in spec.stages.iter().enumerate() {
        let n = i + 1;
        let effort = stage_effort(stage, job_effort, default_effort);

        // Resolve the stage dispatcher: both fields set → dedicated backend
        // (fire-time factory + (kind, model) cache, `latest` sentinel honoured
        // inside resolve_dispatcher_for); `same` / a half-spec / neither →
        // router.
        let dispatcher = match own_model(stage.dispatcher, stage.model.as_deref()) {
            OwnModel::Pinned(kind, model) => {
                resolve_dispatcher_for(kind, model, fallback, factory, cache).await
            }
            OwnModel::Same | OwnModel::Unset => fallback.clone(),
        };
        let stage_model = dispatcher.model_label_for(&agent.handle.name);

        let brief_rel = stage_brief_path(job_name, n, started_tw);
        let brief_abs = agent.handle.repo_path.join(&brief_rel);

        // Light pipeline-stage preamble for context, then the spec-exact
        // assembly (own prompt + previous output injection).
        // Each stage has the job's whole limit, from when it starts.
        let limit_line = crate::bot::job_limit::prompt_line(
            crate::bot::job_limit::Timed::Stage,
            crate::bot::turn_control::limit_or(crate::bot::job_limit::DEFAULT),
            chrono::Utc::now(),
        );
        let preamble = format!(
            "[cron pipeline「{job_name}」stage {n}/{total}] \
             這是背景排程的固定跨模型鏈階段，不在對話 thread 中執行。\
             請直接產出本階段結果，下一階段會自動收到你的輸出。\n\n{limit_line}"
        );
        let dispatch_text = format!(
            "{preamble}{}",
            assemble_stage_prompt(&stage.prompt, prev.as_ref())
        );

        // ⏹ pressed while the answer was on its way still ends the chain here.
        match dispatcher
            .dispatch_ephemeral(agent, "owner", &dispatch_text, effort)
            .await
            .and_then(|resp| crate::bot::turn_control::check(&agent.handle.name).map(|_| resp))
        {
            Ok(resp) => {
                let model = resp
                    .actual_model
                    .clone()
                    .unwrap_or_else(|| stage_model.clone());
                write_brief(&brief_abs, &resp.text, job_name, n);
                completed_briefs.push(brief_rel.clone());
                outcomes.push(StageOutcome {
                    stage_num: n,
                    model: model.clone(),
                    ok: true,
                });
                prev = Some(PrevStageOutput {
                    stage_num: n,
                    model,
                    text: resp.text,
                    brief_path: brief_abs.display().to_string(),
                });
            }
            Err(e) => {
                outcomes.push(StageOutcome {
                    stage_num: n,
                    model: stage_model.clone(),
                    ok: false,
                });
                let err_head: String = e.to_string().chars().take(300).collect();
                let briefs_str = if completed_briefs.is_empty() {
                    "（無）".to_string()
                } else {
                    completed_briefs.join("、")
                };
                let report = format!(
                    "⚠ pipeline「{job_name}」在 stage {n}/{total}（{stage_model}）失敗：\
                     {err_head}；已完成的產出：{briefs_str}"
                );
                return PipelineRun {
                    outcomes,
                    completed_briefs,
                    final_output: None,
                    failure: Some(PipelineFailure {
                        stage_num: n,
                        total,
                        model: stage_model,
                        error: e.to_string(),
                        status: super::runs::RunStatus::from(&e),
                        report,
                    }),
                };
            }
        }
    }

    // Whole chain succeeded → the last stage's output is the final reply.
    let final_output = prev.map(|p| (p.text, p.model));
    PipelineRun {
        outcomes,
        completed_briefs,
        final_output,
        failure: None,
    }
}

/// Write a stage's output to its brief file (creating the date dir). The brief
/// is the durable record AND the read-the-rest target when the next stage's
/// injection is truncated, so a write failure is warned but non-fatal — the
/// dispatch itself already succeeded.
fn write_brief(brief_abs: &Path, text: &str, job_name: &str, n: usize) {
    if let Some(dir) = brief_abs.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            warn!(
                target: "kage::cron",
                job = job_name,
                stage = n,
                "pipeline brief dir create failed (output not persisted): {e}"
            );
            return;
        }
    }
    if let Err(e) = std::fs::write(brief_abs, text) {
        warn!(
            target: "kage::cron",
            job = job_name,
            stage = n,
            "pipeline brief write failed (output not persisted): {e}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{AgentHandle, LoadedAgent};
    use crate::bot::dispatcher::{
        AgentDispatcher, AgentResponse, DispatchError, MockDispatcher,
    };
    use crate::config::BoundarySpec;
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::path::Path;
    use tokio::sync::Mutex;

    fn tw(s: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(s).unwrap()
    }

    fn stage(prompt: &str, d: Option<DispatcherKind>, m: Option<&str>, e: Option<u8>) -> PipelineStage {
        PipelineStage {
            dispatcher: d,
            model: m.map(|s| s.to_string()),
            effort: e,
            prompt: prompt.into(),
        }
    }

    fn agent_in(dir: &Path) -> LoadedAgent {
        LoadedAgent {
            handle: AgentHandle {
                name: "財務".into(),
                repo_path: dir.to_path_buf(),
            },
            boundary: BoundarySpec::default(),
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        }
    }

    #[test]
    fn assemble_first_stage_is_the_prompt_after_the_clock() {
        let now = "2026-08-01T02:20:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap();
        let head = crate::bot::queue::now_line(now);
        assert_eq!(
            assemble_stage_prompt_at("初篩指示", None, now),
            format!("{head}初篩指示")
        );
    }

    #[test]
    fn every_cron_stage_knows_what_time_it_is() {
        // 排程工作比對話更需要時間：現場沒有人可以糾正一份把日期寫錯的報告，
        // 而寫錯日期的盤中報告比沒有報告更糟。
        let now = "2026-08-01T02:20:00Z".parse::<chrono::DateTime<chrono::Utc>>().unwrap();
        let out = assemble_stage_prompt_at("初篩指示", None, now);
        assert!(out.starts_with("【現在時間】"), "時間要在最前面：{out}");
        assert!(out.contains("2026-08-01 10:20"), "必須是台北時間：{out}");
        assert!(!out.contains("02:20"), "不可以露出 UTC：{out}");
    }

    #[test]
    fn assemble_injects_previous_output_with_separator() {
        let prev = PrevStageOutput {
            stage_num: 1,
            model: "opus".into(),
            text: "股票清單 A B C".into(),
            brief_path: "/data/財務/memory/briefs/2026-07-16/0030-x-stage1.md".into(),
        };
        let out = assemble_stage_prompt("審查指示", Some(&prev));
        assert!(out.contains("審查指示"));
        // 時間行在最前面，接著才是這一階段的指示。
        assert!(out.starts_with("【現在時間】"));
        assert!(out.contains("=== 上一階段（stage 1，opus）輸出 ==="));
        assert!(out.contains("股票清單 A B C"));
        // Short output is not truncated → no read-the-rest note.
        assert!(!out.contains("已截斷"));
    }

    #[test]
    fn assemble_truncates_oversized_output_and_appends_path() {
        // Multibyte content past 16 KB must truncate on a char boundary.
        let big = "股".repeat(MAX_INJECT_BYTES); // 3 bytes each → way over 16 KB
        let prev = PrevStageOutput {
            stage_num: 2,
            model: "gpt-5.6-sol".into(),
            text: big,
            brief_path: "/data/財務/memory/briefs/2026-07-16/0030-x-stage2.md".into(),
        };
        let out = assemble_stage_prompt("終審指示", Some(&prev));
        assert!(out.contains("已截斷"));
        assert!(out.contains("stage2.md"), "must point at the brief to read the rest");
        // The whole assembled prompt is valid UTF-8 (no split char) by construction.
        assert!(std::str::from_utf8(out.as_bytes()).is_ok());
    }

    #[test]
    fn stage_effort_prefers_stage_then_job_then_default() {
        let s_none = stage("p", None, None, None);
        assert_eq!(stage_effort(&s_none, None, EffortLevel::L3), EffortLevel::L3);
        // Job effort used when stage has none.
        assert_eq!(stage_effort(&s_none, Some(4), EffortLevel::L3), EffortLevel::L4);
        // Stage effort wins over job effort.
        let s5 = stage("p", None, None, Some(5));
        assert_eq!(stage_effort(&s5, Some(4), EffortLevel::L3), EffortLevel::L5);
        // Out-of-range stage effort falls through to job, then default.
        let s_bad = stage("p", None, None, Some(9));
        assert_eq!(stage_effort(&s_bad, Some(2), EffortLevel::L3), EffortLevel::L2);
        assert_eq!(stage_effort(&s_bad, None, EffortLevel::L3), EffortLevel::L3);
    }

    /// Dispatcher whose ephemeral dispatch always fails — used to prove the
    /// chain aborts and later stages never run.
    struct FailingMock;
    #[async_trait]
    impl AgentDispatcher for FailingMock {
        async fn dispatch(
            &self,
            _a: &LoadedAgent,
            _r: &str,
            _t: &str,
        ) -> Result<AgentResponse, DispatchError> {
            Err(DispatchError::Backend {
                agent: "財務".into(),
                message: "boom: model unavailable".into(),
            })
        }
        fn model_label(&self) -> String {
            "fail-model".into()
        }
    }

    #[tokio::test]
    async fn stage_failure_aborts_chain_and_third_stage_never_runs() {
        let dir = tempfile::tempdir().unwrap();
        let agent = agent_in(dir.path());
        let spec = PipelineSpec {
            stages: vec![
                stage("初篩", Some(DispatcherKind::Claude), Some("opus"), None),
                stage("審查", Some(DispatcherKind::Codex), Some("boom"), None),
                stage("終審", Some(DispatcherKind::Claude), Some("opus"), None),
            ],
        };
        let fallback: Arc<dyn AgentDispatcher> = Arc::new(MockDispatcher::returning("router"));
        let cache: OverrideCache = Mutex::new(HashMap::new());
        // Factory: any model containing "boom" fails; everything else succeeds.
        let factory: DispatcherFactory = Arc::new(|_k, m: Option<String>| {
            Box::pin(async move {
                let fails = m.as_deref().is_some_and(|s| s.contains("boom"));
                let d: Arc<dyn AgentDispatcher> = if fails {
                    Arc::new(FailingMock)
                } else {
                    Arc::new(MockDispatcher::returning("stage-ok"))
                };
                Ok(d)
            })
        });

        let run = run_pipeline(
            &spec,
            &agent,
            "夜間摘要三審",
            None,
            EffortLevel::L3,
            tw("2026-07-16T00:30:00+08:00"),
            &fallback,
            Some(&factory),
            &cache,
        )
        .await;

        // Only two stages executed (1 ok, 2 fail); stage 3 never ran.
        assert_eq!(run.outcomes.len(), 2, "third stage must not run after abort");
        assert!(run.outcomes[0].ok);
        assert!(!run.outcomes[1].ok);
        assert!(run.final_output.is_none());
        let f = run.failure.expect("failure reported");
        assert_eq!(f.stage_num, 2);
        assert_eq!(f.total, 3);
        assert!(f.report.contains("stage 2/3"), "{}", f.report);
        assert!(f.report.contains("boom"), "error head included: {}", f.report);
        // Only stage 1's brief was written (stage 2 failed before writing).
        assert_eq!(run.completed_briefs.len(), 1);
        assert!(run.completed_briefs[0].ends_with("-stage1.md"));
        assert!(dir.path().join(&run.completed_briefs[0]).exists());
    }

    /// Answers, but ⏹ is pressed just before the answer arrives.
    struct StoppedWhileAnswering;
    #[async_trait]
    impl AgentDispatcher for StoppedWhileAnswering {
        async fn dispatch(
            &self,
            _a: &LoadedAgent,
            _r: &str,
            _t: &str,
        ) -> Result<AgentResponse, DispatchError> {
            crate::bot::turn_control::current().expect("the chain runs behind a card").cancel();
            Ok(AgentResponse::text_only("too late"))
        }
    }

    /// The chain has a ⏹ button; once it is pressed nothing more of it runs and
    /// its answer does not go out, even when the model got to the end.
    #[tokio::test]
    async fn a_stop_that_meets_the_last_answer_still_ends_the_chain() {
        let dir = tempfile::tempdir().unwrap();
        let agent = agent_in(dir.path());
        let spec = PipelineSpec { stages: vec![stage("終審", None, None, None)] };
        let fallback: Arc<dyn AgentDispatcher> = Arc::new(StoppedWhileAnswering);
        let cache: OverrideCache = Mutex::new(HashMap::new());
        let run = crate::bot::turn_control::CURRENT
            .scope(
                crate::bot::turn_control::Control::new(),
                run_pipeline(
                    &spec,
                    &agent,
                    "chain",
                    None,
                    EffortLevel::L3,
                    tw("2026-07-16T00:30:00+08:00"),
                    &fallback,
                    None,
                    &cache,
                ),
            )
            .await;
        assert!(run.final_output.is_none(), "{run:?}");
        let failure = run.failure.expect("reported as stopped");
        assert!(failure.report.contains("stage 1/1") && failure.report.contains("已中斷"), "{}", failure.report);
    }

    #[tokio::test]
    async fn full_chain_success_writes_all_briefs_and_returns_last_output() {
        let dir = tempfile::tempdir().unwrap();
        let agent = agent_in(dir.path());
        let spec = PipelineSpec {
            stages: vec![
                stage("初篩", None, None, None), // router
                stage("終審", None, None, None), // router
            ],
        };
        let fallback: Arc<dyn AgentDispatcher> = Arc::new(MockDispatcher::returning("最終結論"));
        let cache: OverrideCache = Mutex::new(HashMap::new());

        let run = run_pipeline(
            &spec,
            &agent,
            "chain",
            None,
            EffortLevel::L3,
            tw("2026-07-16T00:30:00+08:00"),
            &fallback,
            None,
            &cache,
        )
        .await;

        assert_eq!(run.outcomes.len(), 2);
        assert!(run.outcomes.iter().all(|o| o.ok));
        assert!(run.failure.is_none());
        let (text, _model) = run.final_output.expect("final output");
        assert_eq!(text, "最終結論");
        assert_eq!(run.completed_briefs.len(), 2);
        for b in &run.completed_briefs {
            assert!(dir.path().join(b).exists(), "brief {b} written");
        }
    }
}
