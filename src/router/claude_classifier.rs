//! Subscription Claude CLI classifier; isolated one-shot calls with no tools.
//!
//! [`toolless_command`] / [`run_toolless`] are the one way kage runs a Claude
//! call that must not be able to use any tool; the mail pick uses them too,
//! so the flag set cannot drift between callers.
use super::codex_classifier::{parse_classification, CodexClassifier};
use super::{Classification, Classifier, ClassifierError};
use async_trait::async_trait;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

/// A `claude --print` call that cannot use any tool: tools switched off, no
/// settings files, no MCP servers, no saved session. The prompt is not part
/// of the command line — the caller writes it to the call's stdin — because
/// other local accounts can read a running process's arguments, and a single
/// argument has a size limit. `effort` adds `--effort <value>` when given.
pub fn toolless_command(binary: &Path, model: &str, effort: Option<&str>, cwd: &Path) -> Command {
    let mut cmd = Command::new(binary);
    cmd.args(["--print", "--model", model]);
    if let Some(effort) = effort {
        cmd.args(["--effort", effort]);
    }
    cmd.args([
        "--output-format",
        "json",
        "--tools",
        "",
        "--no-session-persistence",
        "--setting-sources",
        "",
        "--strict-mcp-config",
        "--mcp-config",
        "{\"mcpServers\":{}}",
    ])
    .current_dir(cwd)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    cmd
}

/// Why a tool-free call gave no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToollessError {
    /// The call failed: start-up, deadline, exit status or a reported error.
    Api(String),
    /// The call finished but its output could not be read.
    Parse(String),
}

impl std::fmt::Display for ToollessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ToollessError::Api(m) | ToollessError::Parse(m) => f.write_str(m),
        }
    }
}

/// What the CLI said a tool-free call used, read from its result envelope.
#[derive(Debug, Clone, PartialEq)]
pub struct ToollessUse {
    /// Token counts; a count the CLI did not give stays `None`.
    pub tokens: crate::usage::Tokens,
    /// The CLI's own cost estimate in USD.
    pub cost_usd: Option<f64>,
    /// The model that answered, when the envelope names one.
    pub model: Option<String>,
}

/// The usage a result envelope carries; `None` when it has neither token
/// counts nor a cost.
pub fn toolless_use(envelope: &serde_json::Value) -> Option<ToollessUse> {
    let tokens = envelope.get("usage").map(crate::usage::from_claude_usage).unwrap_or_default();
    let cost_usd = envelope.get("total_cost_usd").and_then(|v| v.as_f64());
    if tokens.is_empty() && cost_usd.is_none() {
        return None;
    }
    let model = envelope.get("modelUsage").and_then(crate::bot::claude_stream::pick_answering_model);
    Some(ToollessUse { tokens, cost_usd, model })
}

/// [`run_toolless_reported`] for a caller that keeps no usage record.
pub async fn run_toolless(
    binary: &Path,
    model: &str,
    effort: Option<&str>,
    prompt: &str,
    deadline: Duration,
) -> Result<String, ToollessError> {
    run_toolless_reported(binary, model, effort, prompt, deadline, |_| {}).await
}

/// Run [`toolless_command`] in a fresh empty directory within `deadline`
/// (start-up included), hand it `prompt` on stdin and return the answer text.
/// The prompt is written while the output is read, so neither side can block
/// the other; an answer from a call that did not take the whole prompt is
/// refused. `used` is told what the call's envelope says it used, before the
/// answer is judged — a call that spent tokens and then failed is told too.
pub async fn run_toolless_reported(
    binary: &Path,
    model: &str,
    effort: Option<&str>,
    prompt: &str,
    deadline: Duration,
    used: impl FnOnce(ToollessUse),
) -> Result<String, ToollessError> {
    let cwd = tempfile::tempdir().map_err(|e| ToollessError::Api(e.to_string()))?;
    let mut child = toolless_command(binary, model, effort, cwd.path())
        .spawn()
        .map_err(|e| ToollessError::Api(format!("process: {e}")))?;
    let mut stdin = child.stdin.take().ok_or_else(|| ToollessError::Api("process: no stdin".into()))?;
    let feed = async move {
        stdin.write_all(prompt.as_bytes()).await?;
        // Dropped at the end of this block: the call sees the prompt end.
        stdin.shutdown().await
    };
    let (fed, output) = timeout(deadline, async { tokio::join!(feed, child.wait_with_output()) })
        .await
        .map_err(|_| ToollessError::Api("timeout".into()))?;
    let output = output.map_err(|e| ToollessError::Api(format!("process: {e}")))?;
    let envelope = serde_json::from_slice::<serde_json::Value>(&output.stdout).ok();
    if let Some(spent) = envelope.as_ref().and_then(toolless_use) {
        used(spent);
    }
    if !output.status.success() {
        return Err(ToollessError::Api(format!("exited {}", output.status)));
    }
    if let Err(e) = fed {
        return Err(ToollessError::Api(format!("prompt not delivered: {e}")));
    }
    let value = envelope.ok_or_else(|| ToollessError::Parse("JSON missing".into()))?;
    if value["is_error"].as_bool() == Some(true) {
        return Err(ToollessError::Api("reported an error".into()));
    }
    value["result"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| ToollessError::Parse("result missing".into()))
}

/// Claude routing backend. Sonnet is the default; no API key is required.
pub struct ClaudeClassifier {
    /// Installed Claude CLI path.
    pub binary: PathBuf,
    /// Model alias or exact model ID.
    pub model: String,
    /// Deadline, including process startup.
    pub call_timeout: Duration,
}
impl Default for ClaudeClassifier {
    fn default() -> Self {
        Self {
            binary: "claude".into(),
            model: "sonnet".into(),
            call_timeout: Duration::from_secs(30),
        }
    }
}
#[async_trait]
impl Classifier for ClaudeClassifier {
    async fn classify(
        &self,
        text: &str,
        candidates: &[&str],
    ) -> Result<Classification, ClassifierError> {
        let result = run_toolless(
            &self.binary,
            &self.model,
            None,
            &CodexClassifier::build_prompt(text, candidates),
            self.call_timeout,
        )
        .await
        .map_err(|e| match e {
            ToollessError::Api(m) => ClassifierError::Api(format!("Claude classifier {m}")),
            ToollessError::Parse(m) => ClassifierError::Parse(format!("Claude classifier {m}")),
        })?;
        parse_classification(&result, candidates)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn cli(dir: &Path, body: &str) -> PathBuf {
        let bin = dir.join("claude");
        std::fs::write(&bin, format!("#!/usr/bin/env python3\nimport sys,json\nsys.stdin.read()\n{body}\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        bin
    }

    const USED: &str = r#"'usage':{'input_tokens':10,'cache_creation_input_tokens':5,'cache_read_input_tokens':7,'output_tokens':3},'total_cost_usd':0.25,'modelUsage':{'small-model':{'outputTokens':1},'big-model':{'outputTokens':2}}"#;

    /// What the envelope says the call used reaches the caller as the CLI
    /// gave it: cache writes counted as input, cache reads apart, the cost,
    /// and the model that wrote most of the answer.
    #[tokio::test]
    async fn a_tool_free_call_tells_its_caller_what_it_used() {
        let d = tempfile::tempdir().unwrap();
        let bin = cli(d.path(), &format!("print(json.dumps({{'result':'ok','is_error':False,{USED}}}))"));
        let mut told = Vec::new();
        let got = run_toolless_reported(&bin, "opus", None, "p", Duration::from_secs(30), |u| told.push(u)).await;
        assert_eq!(got.unwrap(), "ok");
        assert_eq!(
            told,
            vec![ToollessUse {
                tokens: crate::usage::Tokens { input: Some(15), cached_input: Some(7), output: Some(3), total: None, cache_creation: Some(5), ..Default::default() },
                cost_usd: Some(0.25),
                model: Some("big-model".into()),
            }]
        );
    }

    /// A call that spent tokens and then failed — an error envelope, or a
    /// non-zero exit after printing one — is still told; a call whose
    /// envelope names neither tokens nor a cost tells nothing.
    #[tokio::test]
    async fn a_failed_call_that_spent_is_told_and_an_empty_one_is_not() {
        for body in [
            format!("print(json.dumps({{'result':'x','is_error':True,{USED}}}))"),
            format!("print(json.dumps({{'result':'x','is_error':False,{USED}}}))\nsys.exit(3)"),
        ] {
            let d = tempfile::tempdir().unwrap();
            let bin = cli(d.path(), &body);
            let mut told = Vec::new();
            let got = run_toolless_reported(&bin, "opus", None, "p", Duration::from_secs(30), |u| told.push(u)).await;
            assert!(got.is_err(), "{body}");
            assert_eq!(told.len(), 1, "{body}");
            assert_eq!(told[0].cost_usd, Some(0.25));
        }
        let d = tempfile::tempdir().unwrap();
        let bin = cli(d.path(), "print(json.dumps({'result':'ok','is_error':False}))");
        let mut told = Vec::new();
        let got = run_toolless_reported(&bin, "opus", None, "p", Duration::from_secs(30), |u| told.push(u)).await;
        assert_eq!(got.unwrap(), "ok");
        assert!(told.is_empty(), "nothing reported, nothing told: {told:?}");
    }
    #[tokio::test]
    async fn cli_receives_sonnet_and_disabled_tools_and_rejects_unknown_target() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("claude");
        std::fs::write(
            &bin,
            r#"#!/usr/bin/env python3
import sys,json
args=sys.argv[1:]
sent=sys.stdin.read()
assert args[args.index('--model')+1]=='sonnet'
assert args[args.index('--tools')+1]==''
assert args[-2:]==['--mcp-config','{"mcpServers":{}}'], args
assert '--no-session-persistence' in args and '--strict-mcp-config' in args
assert args[args.index('--setting-sources')+1]==''
assert ('Family' in sent or 'Money' in sent) and 'hi' in sent, sent
assert '--' not in args and not any('Family' in a or 'Money' in a for a in args), args
print(json.dumps({'result':'AGENT: Family\nCONFIDENCE: 0.95','is_error':False}))
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let c = ClaudeClassifier {
            binary: bin,
            ..Default::default()
        };
        assert_eq!(c.classify("hi", &["Family"]).await.unwrap().agent, "Family");
        assert!(matches!(
            c.classify("hi", &["Money"]).await,
            Err(ClassifierError::UnknownAgent(_))
        ));
    }

    /// The whole command line, pinned: flags only, in one shared set. There
    /// is nowhere to put a prompt — the builder is not given one.
    #[test]
    fn the_command_line_is_flags_only() {
        let args = |effort| -> Vec<String> {
            toolless_command(Path::new("claude"), "opus", effort, Path::new("."))
                .as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let tail = ["--output-format", "json", "--tools", "", "--no-session-persistence", "--setting-sources", "", "--strict-mcp-config", "--mcp-config", "{\"mcpServers\":{}}"];
        assert_eq!(args(None), [&["--print", "--model", "opus"][..], &tail[..]].concat());
        assert_eq!(args(Some("high")), [&["--print", "--model", "opus", "--effort", "high"][..], &tail[..]].concat());
    }

    fn fake(dir: &Path, body: &str) -> PathBuf {
        let bin = dir.join("claude");
        std::fs::write(&bin, format!("#!/usr/bin/env python3\nimport sys,json,os,time\nargs=sys.argv[1:]\n{body}\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        bin
    }

    /// The prompt goes in on stdin, never on the command line: a process's
    /// arguments can be read by other local accounts, and one argument has a
    /// size limit a long prompt would pass.
    #[tokio::test]
    async fn a_prompt_too_long_for_one_argument_arrives_whole_on_stdin() {
        let d = tempfile::tempdir().unwrap();
        let bin = fake(
            d.path(),
            "sent=sys.stdin.buffer.read()\nassert all(len(a) < 100 for a in args), 'prompt on the command line'\nprint(json.dumps({'result':str(len(sent)),'is_error':False}))",
        );
        let prompt = "信".repeat(100_000);
        let got = run_toolless(&bin, "sonnet", None, &prompt, Duration::from_secs(30)).await;
        assert_eq!(got, Ok(prompt.len().to_string()));
    }

    /// An answer from a call that did not take its whole prompt is not an
    /// answer.
    #[tokio::test]
    async fn an_answer_without_the_whole_prompt_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let bin = fake(
            d.path(),
            "os.close(0)\ntime.sleep(0.3)\nprint(json.dumps({'result':'ok','is_error':False}))",
        );
        let prompt = "x".repeat(1_000_000);
        match run_toolless(&bin, "sonnet", None, &prompt, Duration::from_secs(30)).await {
            Err(ToollessError::Api(m)) => assert!(m.contains("prompt not delivered"), "{m}"),
            other => panic!("refused, not {other:?}"),
        }
    }
}
