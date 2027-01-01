//! Dispatcher-backed eval runner.
//!
//! Loads `<agent_dir>/evals/*.yaml` and calls
//! `AgentDispatcher::dispatch_with_effort` for each. Bypasses router and
//! reviewer — see [`super`] for the rationale.

use std::time::Instant;

use tracing::info;

use crate::agents::LoadedAgent;
use crate::bot::{AgentDispatcher, EffortLevel};

use super::{check_response, finalize, load_evals, EvalError, EvalResult};

/// Summary of an eval run for one agent.
#[derive(Debug, Clone)]
pub struct EvalRunReport {
    /// Agent name (matches `LoadedAgent::handle.name`).
    pub agent: String,
    /// One result per eval, in file-sort order.
    pub results: Vec<EvalResult>,
}

impl EvalRunReport {
    /// Number of evals where every assertion held.
    pub fn passed(&self) -> usize {
        self.results.iter().filter(|r| r.passed).count()
    }
    /// Number of evals with ≥ 1 assertion failure.
    pub fn failed(&self) -> usize {
        self.results.iter().filter(|r| !r.passed).count()
    }
    /// True iff every eval passed.
    pub fn all_passed(&self) -> bool {
        self.failed() == 0
    }
}

pub async fn run_evals_for_agent(
    agent: &LoadedAgent,
    role: &str,
    effort: EffortLevel,
    dispatcher: &dyn AgentDispatcher,
) -> Result<EvalRunReport, EvalError> {
    let evals = load_evals(&agent.handle.repo_path)?;
    let mut results = Vec::with_capacity(evals.len());

    for (path, eval) in evals {
        let file = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("<unknown>")
            .to_string();

        info!(
            target: "kage::eval",
            agent = agent.handle.name,
            eval = eval.name,
            file = file,
            "running eval"
        );

        let start = Instant::now();
        match dispatcher
            .dispatch_with_effort(agent, role, &eval.prompt, effort)
            .await
        {
            Ok(response) => {
                let failures = check_response(&eval, &response.text);
                results.push(finalize(
                    file,
                    eval.name,
                    failures,
                    response.text.chars().count(),
                    start,
                ));
            }
            Err(e) => {
                // Per-eval dispatcher error → mark this eval failed but
                // continue. The error message is the sole failure entry.
                results.push(finalize(
                    file,
                    eval.name,
                    vec![format!("dispatcher error: {e}")],
                    0,
                    start,
                ));
            }
        }
    }

    Ok(EvalRunReport {
        agent: agent.handle.name.clone(),
        results,
    })
}

/// Pretty-print a run report as a fixed-width table to stdout. Designed
/// for the `kage eval` CLI — single agent per call. Returns true when
/// every eval passed.
pub fn print_report(report: &EvalRunReport) -> bool {
    println!("=== eval report — agent: {} ===", report.agent);
    if report.results.is_empty() {
        println!("(no evals)");
        return true;
    }
    let name_w = report
        .results
        .iter()
        .map(|r| r.name.chars().count())
        .max()
        .unwrap_or(4)
        .max(4);
    println!(
        "{:<name_w$} {:>6} {:>6} {:>4}  {}",
        "name",
        "pass",
        "ms",
        "len",
        "failures",
        name_w = name_w
    );
    for r in &report.results {
        let mark = if r.passed { "PASS" } else { "FAIL" };
        let fail_str = if r.failures.is_empty() {
            String::new()
        } else {
            r.failures.join("; ")
        };
        println!(
            "{:<name_w$} {:>6} {:>6} {:>4}  {}",
            r.name,
            mark,
            r.elapsed_ms,
            r.response_len,
            fail_str,
            name_w = name_w
        );
    }
    println!(
        "—— {} / {} passed",
        report.passed(),
        report.results.len()
    );
    report.all_passed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentHandle;
    use crate::bot::{AgentResponse, DispatchError, MockDispatcher};
    use crate::config::{AgentRouting, BoundarySpec};
    use std::path::PathBuf;
    use tempfile::tempdir;

    fn agent_at(dir: &std::path::Path, name: &str) -> LoadedAgent {
        LoadedAgent {
            handle: AgentHandle {
                name: name.to_string(),
                repo_path: dir.to_path_buf(),
            },
            boundary: BoundarySpec {
                allowed_roles: vec!["owner".into()],
                cannot_share_with: vec![],
                allowed_skills: None,
            },
            persistent_session: false,
            routing: AgentRouting::default(),
            thread_id: 0,
        }
    }

    fn write_eval(dir: &std::path::Path, name: &str, body: &str) {
        std::fs::create_dir_all(dir.join("evals")).unwrap();
        std::fs::write(dir.join("evals").join(name), body).unwrap();
    }

    #[tokio::test]
    async fn passing_eval_marked_pass() {
        let dir = tempdir().unwrap();
        write_eval(
            dir.path(),
            "a.yaml",
            r#"
name: "echo"
prompt: "hi"
expect:
  contains: ["mock"]
"#,
        );
        let agent = agent_at(dir.path(), "test");
        let dispatcher = MockDispatcher::returning("mock reply");

        let report = run_evals_for_agent(&agent, "owner", EffortLevel::default(), &dispatcher)
            .await
            .unwrap();
        assert_eq!(report.results.len(), 1);
        assert!(report.results[0].passed, "{:?}", report.results[0]);
        assert!(report.all_passed());
    }

    #[tokio::test]
    async fn failing_eval_records_reason() {
        let dir = tempdir().unwrap();
        write_eval(
            dir.path(),
            "a.yaml",
            r#"
name: "expects-substring"
prompt: "hi"
expect:
  contains: ["NEVER_PRESENT"]
"#,
        );
        let agent = agent_at(dir.path(), "test");
        let dispatcher = MockDispatcher::returning("hello world");

        let report = run_evals_for_agent(&agent, "owner", EffortLevel::default(), &dispatcher)
            .await
            .unwrap();
        assert_eq!(report.results.len(), 1);
        assert!(!report.results[0].passed);
        assert!(report.results[0].failures[0].contains("NEVER_PRESENT"));
    }

    #[tokio::test]
    async fn evals_run_in_sorted_order() {
        let dir = tempdir().unwrap();
        write_eval(dir.path(), "b-second.yaml", "name: b\nprompt: hi\n");
        write_eval(dir.path(), "a-first.yaml", "name: a\nprompt: hi\n");
        let agent = agent_at(dir.path(), "test");
        let dispatcher = MockDispatcher::returning("ok");

        let report = run_evals_for_agent(&agent, "owner", EffortLevel::default(), &dispatcher)
            .await
            .unwrap();
        assert_eq!(report.results[0].file, "a-first.yaml");
        assert_eq!(report.results[1].file, "b-second.yaml");
    }

    #[tokio::test]
    async fn dispatcher_error_becomes_failed_eval_not_runtime_error() {
        struct ErrDispatcher;
        #[async_trait::async_trait]
        impl AgentDispatcher for ErrDispatcher {
            async fn dispatch(
                &self,
                _agent: &LoadedAgent,
                _destination_role: &str,
                _user_text: &str,
            ) -> Result<AgentResponse, DispatchError> {
                Err(DispatchError::Backend {
                    agent: "test".into(),
                    message: "synthetic failure".into(),
                })
            }
        }

        let dir = tempdir().unwrap();
        write_eval(dir.path(), "a.yaml", "name: a\nprompt: hi\n");
        let agent = agent_at(dir.path(), "test");

        let report =
            run_evals_for_agent(&agent, "owner", EffortLevel::default(), &ErrDispatcher)
                .await
                .unwrap();
        assert_eq!(report.failed(), 1);
        assert!(report.results[0].failures[0].contains("synthetic failure"));
    }

    #[test]
    fn print_report_returns_true_when_all_pass() {
        let report = EvalRunReport {
            agent: "test".into(),
            results: vec![EvalResult {
                file: "a.yaml".into(),
                name: "a".into(),
                passed: true,
                failures: vec![],
                elapsed_ms: 10,
                response_len: 5,
            }],
        };
        assert!(print_report(&report));
    }

    #[test]
    fn print_report_returns_false_when_any_fail() {
        let report = EvalRunReport {
            agent: "test".into(),
            results: vec![
                EvalResult {
                    file: "a.yaml".into(),
                    name: "a".into(),
                    passed: true,
                    failures: vec![],
                    elapsed_ms: 10,
                    response_len: 5,
                },
                EvalResult {
                    file: "b.yaml".into(),
                    name: "b".into(),
                    passed: false,
                    failures: vec!["nope".into()],
                    elapsed_ms: 5,
                    response_len: 3,
                },
            ],
        };
        assert!(!print_report(&report));
    }

    #[test]
    fn run_report_no_evals_returns_no_evals_error() {
        let dir = tempdir().unwrap();
        // No evals/ subdir.
        let _ = dir.path();
        let agent = agent_at(dir.path(), "test");
        // load_evals (sync) is enough to verify the error path; the async
        // runner just bubbles the same error.
        let err = load_evals(&agent.handle.repo_path).unwrap_err();
        matches!(err, EvalError::NoEvals { .. });
        let _ = PathBuf::from("/dev/null"); // silence unused
    }
}
