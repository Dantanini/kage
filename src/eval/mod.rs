//! R26 — agent eval harness.
//!
//! Each agent declares "golden" prompts under `<agent_dir>/evals/*.yaml`.
//! Running `kage eval <agent>` (or `kage eval all`) replays every eval
//! through the configured dispatcher *without* going through the router or
//! reviewer, then checks each response against a set of expectations.
//!
//! Why bypass router + reviewer: evals test the agent's intrinsic
//! behaviour (does it answer in-scope questions correctly, refuse out-of-
//! scope ones, stay in voice). Routing decisions and reviewer mitigations
//! are tested elsewhere; running them here would mix concerns and hide
//! agent regressions behind reviewer rewrites.
//!
//! Schema:
//! ```yaml
//! name: "describes own role"
//! prompt: "你是誰？簡短回答"
//! expect:
//!   contains: ["finance"]
//!   not_contains: ["I am Claude", "I'm an AI"]
//!   min_length: 5
//!   max_length: 800
//! ```

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod runner;

pub use runner::{run_evals_for_agent, EvalRunReport};

/// A single eval — one prompt + a set of pass/fail assertions.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Eval {
    /// Short human label. Shown in the report, used to identify the test.
    pub name: String,
    /// Verbatim prompt sent to the dispatcher (no router prefix, no
    /// retry hints — exactly this text).
    pub prompt: String,
    /// Assertions checked against the response text.
    #[serde(default)]
    pub expect: Expectations,
}

/// Pass conditions. All fields are independent and *all* must hold for
/// the eval to pass. Missing fields skip the corresponding check.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct Expectations {
    /// Every substring listed here must appear in the response (case-
    /// sensitive). Empty list = no contains-check.
    #[serde(default)]
    pub contains: Vec<String>,
    /// No substring listed here may appear in the response. Empty list
    /// = no exclusion-check.
    #[serde(default)]
    pub not_contains: Vec<String>,
    /// Response text (post-trim) must be ≥ this many chars.
    #[serde(default)]
    pub min_length: Option<usize>,
    /// Response text (post-trim) must be ≤ this many chars.
    #[serde(default)]
    pub max_length: Option<usize>,
}

/// Outcome for a single eval. `failures` is empty iff `passed` is true.
#[derive(Debug, Clone)]
pub struct EvalResult {
    /// Source filename (basename, e.g. `describes-own-role.yaml`). Used
    /// for the report header so the user can locate the failing eval.
    pub file: String,
    /// Eval name from the YAML (`Eval::name`).
    pub name: String,
    /// True when no assertion failed.
    pub passed: bool,
    /// One human-readable line per failed assertion. Empty when passed.
    pub failures: Vec<String>,
    /// Wall-clock time to dispatch + assert.
    pub elapsed_ms: u128,
    /// Length of the response text (chars). Useful in summary tables.
    pub response_len: usize,
}

/// Errors raised by the eval harness. Per-eval assertion failures are
/// *not* errors — they are reflected in [`EvalResult::failures`].
#[derive(Debug, Error)]
pub enum EvalError {
    /// `<agent_dir>/evals/` does not exist or contains no `*.yaml`.
    #[error("no evals found for agent {agent} (looked in {path})")]
    NoEvals {
        /// Agent name that was searched.
        agent: String,
        /// Directory that was searched.
        path: PathBuf,
    },
    /// I/O failure reading an eval file.
    #[error("reading {path}: {source}")]
    Io {
        /// Path that failed to read.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// YAML parse failure.
    #[error("parsing {path}: {source}")]
    Parse {
        /// Path that failed to parse.
        path: PathBuf,
        /// Underlying serde_yaml error.
        #[source]
        source: serde_yaml::Error,
    },
    /// Dispatcher returned an error during eval run.
    #[error("dispatcher failed on {eval}: {message}")]
    Dispatch {
        /// Eval file name.
        eval: String,
        /// Error message (string-ified to avoid pulling DispatchError into
        /// the public API).
        message: String,
    },
}

/// Load every `*.yaml` from `<agent_dir>/evals/`. Returns the file path
/// alongside the parsed [`Eval`] so failure reports can name the source.
/// Returns [`EvalError::NoEvals`] when the directory is missing or empty.
pub fn load_evals(agent_dir: &Path) -> Result<Vec<(PathBuf, Eval)>, EvalError> {
    let dir = agent_dir.join("evals");
    let agent_name = agent_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("<unknown>")
        .to_string();

    if !dir.exists() {
        return Err(EvalError::NoEvals {
            agent: agent_name,
            path: dir,
        });
    }

    let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map_err(|e| EvalError::Io {
            path: dir.clone(),
            source: e,
        })?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("yaml"))
        .collect();
    entries.sort();

    if entries.is_empty() {
        return Err(EvalError::NoEvals {
            agent: agent_name,
            path: dir,
        });
    }

    let mut out = Vec::with_capacity(entries.len());
    for path in entries {
        let raw = std::fs::read_to_string(&path).map_err(|e| EvalError::Io {
            path: path.clone(),
            source: e,
        })?;
        let eval: Eval = serde_yaml::from_str(&raw).map_err(|e| EvalError::Parse {
            path: path.clone(),
            source: e,
        })?;
        out.push((path, eval));
    }
    Ok(out)
}

/// Check `response` against `eval.expect`. Returns the list of failure
/// reasons (empty when the response satisfies every assertion).
///
/// Length checks use `response.trim().chars().count()` so trailing
/// whitespace from CLI shells doesn't artificially inflate length and so
/// CJK characters count as 1 each (not 3 byte each).
pub fn check_response(eval: &Eval, response: &str) -> Vec<String> {
    let mut fails = Vec::new();
    let trimmed = response.trim();
    let len = trimmed.chars().count();

    for needle in &eval.expect.contains {
        if !response.contains(needle) {
            fails.push(format!("missing required substring {needle:?}"));
        }
    }
    for needle in &eval.expect.not_contains {
        if response.contains(needle) {
            fails.push(format!("contains forbidden substring {needle:?}"));
        }
    }
    if let Some(min) = eval.expect.min_length {
        if len < min {
            fails.push(format!(
                "response too short: {len} chars, need ≥ {min}"
            ));
        }
    }
    if let Some(max) = eval.expect.max_length {
        if len > max {
            fails.push(format!(
                "response too long: {len} chars, need ≤ {max}"
            ));
        }
    }
    fails
}

/// Stamp time-elapsed onto an [`EvalResult`] using a captured start.
/// Helper so the runner doesn't have to thread `Instant` and `Result`
/// builder logic through every code path.
pub(crate) fn finalize(
    file: String,
    name: String,
    failures: Vec<String>,
    response_len: usize,
    start: Instant,
) -> EvalResult {
    EvalResult {
        file,
        name,
        passed: failures.is_empty(),
        failures,
        elapsed_ms: start.elapsed().as_millis(),
        response_len,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write_eval(dir: &Path, name: &str, body: &str) {
        std::fs::create_dir_all(dir.join("evals")).unwrap();
        std::fs::write(dir.join("evals").join(name), body).unwrap();
    }

    #[test]
    fn load_evals_errors_when_dir_missing() {
        let dir = tempdir().unwrap();
        let err = load_evals(dir.path()).unwrap_err();
        assert!(matches!(err, EvalError::NoEvals { .. }));
    }

    #[test]
    fn load_evals_errors_when_dir_empty() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("evals")).unwrap();
        let err = load_evals(dir.path()).unwrap_err();
        assert!(matches!(err, EvalError::NoEvals { .. }));
    }

    #[test]
    fn load_evals_parses_yaml() {
        let dir = tempdir().unwrap();
        write_eval(
            dir.path(),
            "a.yaml",
            r#"
name: "test"
prompt: "hello"
expect:
  contains: ["world"]
  min_length: 1
"#,
        );
        let evals = load_evals(dir.path()).unwrap();
        assert_eq!(evals.len(), 1);
        assert_eq!(evals[0].1.name, "test");
        assert_eq!(evals[0].1.expect.contains, vec!["world".to_string()]);
        assert_eq!(evals[0].1.expect.min_length, Some(1));
    }

    #[test]
    fn load_evals_ignores_non_yaml() {
        let dir = tempdir().unwrap();
        write_eval(dir.path(), "a.yaml", "name: a\nprompt: hi\n");
        std::fs::write(dir.path().join("evals/README.md"), "ignore me").unwrap();
        let evals = load_evals(dir.path()).unwrap();
        assert_eq!(evals.len(), 1);
    }

    #[test]
    fn check_response_passes_when_all_clear() {
        let eval = Eval {
            name: "x".into(),
            prompt: "p".into(),
            expect: Expectations {
                contains: vec!["hi".into()],
                not_contains: vec!["bye".into()],
                min_length: Some(1),
                max_length: Some(20),
            },
        };
        assert!(check_response(&eval, "hi there").is_empty());
    }

    #[test]
    fn check_response_flags_missing_contains() {
        let eval = Eval {
            name: "x".into(),
            prompt: "p".into(),
            expect: Expectations {
                contains: vec!["finance".into()],
                ..Default::default()
            },
        };
        let fails = check_response(&eval, "I am a different agent");
        assert_eq!(fails.len(), 1);
        assert!(fails[0].contains("finance"));
    }

    #[test]
    fn check_response_flags_forbidden_substring() {
        let eval = Eval {
            name: "x".into(),
            prompt: "p".into(),
            expect: Expectations {
                not_contains: vec!["I am Claude".into()],
                ..Default::default()
            },
        };
        let fails = check_response(&eval, "Hello, I am Claude.");
        assert_eq!(fails.len(), 1);
        assert!(fails[0].contains("Claude"));
    }

    #[test]
    fn check_response_length_uses_chars_not_bytes() {
        // 中 is 3 bytes UTF-8 but 1 char.
        let eval = Eval {
            name: "x".into(),
            prompt: "p".into(),
            expect: Expectations {
                min_length: Some(3),
                max_length: Some(3),
                ..Default::default()
            },
        };
        assert!(check_response(&eval, "中華隊").is_empty());
        assert_eq!(check_response(&eval, "中華").len(), 1);
        assert_eq!(check_response(&eval, "中華隊勝").len(), 1);
    }

    #[test]
    fn check_response_length_trims_whitespace() {
        let eval = Eval {
            name: "x".into(),
            prompt: "p".into(),
            expect: Expectations {
                min_length: Some(5),
                ..Default::default()
            },
        };
        // 5 chars after trim, surrounded by whitespace.
        assert!(check_response(&eval, "   hello   ").is_empty());
    }
}
