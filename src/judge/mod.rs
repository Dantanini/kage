//! One entry for calls that only judge text kage hands them.
//!
//! [`ask`] is the one place that turns a dispatcher kind into a call that
//! cannot use any tool ([`Vendor::toolless_turn`]) and puts what it used in
//! the usage log; every caller that wants a model's opinion on a piece of
//! text goes through it, so a new vendor answers the question once.
//! [`numbered`] and [`marks`] are the list format for judging many small
//! items in one call: one line per item, read item by item.

pub mod credentials;

use std::path::Path;
use std::time::{Duration, Instant};

use crate::bot::vendor::{ToollessTurn, Vendor};
use crate::config::DispatcherKind;
use crate::router::claude_classifier::{run_toolless_reported, ToollessError, ToollessUse};

/// The model a judgement runs on where the tool-free call is the Claude CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaudeModel<'a> {
    /// Model alias or exact model ID.
    pub model: &'a str,
    /// `--effort` value, when the caller sets one.
    pub effort: Option<&'a str>,
}

impl ClaudeModel<'static> {
    /// Yes/no marks over many short items.
    pub const QUICK: Self = Self { model: "haiku", effort: None };
    /// A judgement where a loose "yes" costs something.
    pub const CAREFUL: Self = Self { model: "sonnet", effort: None };
}

/// One judgement call.
#[derive(Debug, Clone, Copy)]
pub struct Ask<'a> {
    /// The CLI of the dispatcher kind [`ask`] is given.
    pub binary: &'a Path,
    /// Agent the usage is logged under.
    pub agent: &'a str,
    /// What the call was for, in the usage log.
    pub note: Option<&'static str>,
    /// The model, where the call runs on the Claude CLI.
    pub claude: ClaudeModel<'a>,
    /// The whole prompt; it reaches the call on stdin.
    pub prompt: &'a str,
    /// Deadline, start-up included.
    pub deadline: Duration,
}

/// Why there is no judgement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unavailable {
    /// This dispatcher kind cannot run a call without tools; its reason.
    NoToolFreeCall(&'static str),
    /// The call was made and gave no answer.
    Failed(ToollessError),
}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unavailable::NoToolFreeCall(why) => f.write_str(why),
            Unavailable::Failed(e) => e.fmt(f),
        }
    }
}

/// Ask a model that cannot use any tool, and return its answer text. What the
/// call used goes into the usage log under `ask.agent`, whether or not it
/// answered. A kind with no tool-free call is refused with the vendor's
/// reason — never run with tools instead.
pub async fn ask(kind: DispatcherKind, ask: Ask<'_>) -> Result<String, Unavailable> {
    match Vendor::toolless_turn(kind) {
        ToollessTurn::ClaudeCli => {
            let started = Instant::now();
            let used = |used: ToollessUse| {
                crate::usage::record(crate::usage::TurnUsage {
                    agent: ask.agent.to_string(),
                    vendor: Vendor::Claude.key(),
                    model: used.model,
                    tokens: used.tokens,
                    cost_usd: used.cost_usd,
                    secs: started.elapsed().as_secs_f64(),
                    trace: crate::usage::current_trace(),
                    note: ask.note,
                });
            };
            run_toolless_reported(ask.binary, ask.claude.model, ask.claude.effort, ask.prompt, ask.deadline, used)
                .await
                .map_err(Unavailable::Failed)
        }
        ToollessTurn::NotApplicable(why) => Err(Unavailable::NoToolFreeCall(why)),
    }
}

/// The answer format [`marks`] reads; a prompt that uses [`numbered`] ends
/// its instructions with this line.
pub const MARKS_FORMAT: &str = "每則回一行，格式：編號|1或0|不超過 15 字的理由。不要其他文字。";

/// `items` laid out for one call, numbered from 1 in the order given.
pub fn numbered<'a>(items: impl IntoIterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for (i, text) in items.into_iter().enumerate() {
        out.push_str(&format!("### {}\n{text}\n\n", i + 1));
    }
    out
}

/// The answer for one numbered item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    /// The item was marked `1`.
    pub yes: bool,
    /// The model's short reason. It may quote the item: not for a report.
    pub why: String,
}

/// The answers to `count` numbered items, one slot per item in order; `None`
/// where the reply has no usable line for that item. Each line is read on its
/// own: a line that is not in the format, or names a number that was not
/// asked, is left out without touching the others, and the first usable line
/// for a number is the one that counts.
pub fn marks(reply: &str, count: usize) -> Vec<Option<Mark>> {
    let mut out: Vec<Option<Mark>> = vec![None; count];
    for line in reply.lines() {
        let Some((number, mark)) = mark_line(line) else { continue };
        if let Some(slot) = number.checked_sub(1).and_then(|i| out.get_mut(i)) {
            if slot.is_none() {
                *slot = Some(mark);
            }
        }
    }
    out
}

/// `12|1|reason` — the number, the mark, and whatever follows as the reason.
/// The mark is `1` or `0` and nothing else: `0.9` or `01` is not an answer.
fn mark_line(line: &str) -> Option<(usize, Mark)> {
    let (number, rest) = line.split_once('|')?;
    let number = number.trim().parse::<usize>().ok()?;
    let (mark, why) = rest.split_once('|').unwrap_or((rest, ""));
    let yes = match mark.trim() {
        "1" => true,
        "0" => false,
        _ => return None,
    };
    Some((number, Mark { yes, why: why.trim().to_string() }))
}

/// Test support: a fake CLI put in place by a child `sh`, not this process.
/// The test binary is threaded; a fork on another thread can inherit a write
/// handle of ours, and the kernel then refuses to run the file ("Text file
/// busy").
#[cfg(test)]
#[cfg(unix)]
pub(crate) fn installed_cli(dir: &Path, text: &str) -> std::path::PathBuf {
    let (source, target) = (dir.join("claude.src"), dir.join("claude"));
    std::fs::write(&source, text).unwrap();
    let installed = std::process::Command::new("sh")
        .args(["-c", r#"cp "$1" "$2" && chmod 700 "$2""#, "sh"])
        .args([&source, &target])
        .status()
        .unwrap();
    assert!(installed.success(), "could not install the fake cli");
    target
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(yes: bool, why: &str) -> Option<Mark> {
        Some(Mark { yes, why: why.to_string() })
    }

    #[test]
    fn each_line_is_read_on_its_own() {
        let reply = "1|0|沒有值\n說明：以下是結果\n2 | 1 | 有密碼\n3|2|壞的\n9|1|沒問這一則\n0|1|沒有第零則\n4|1\n2|0|後來又說沒有\n";
        assert_eq!(
            marks(reply, 5),
            vec![mark(false, "沒有值"), mark(true, "有密碼"), None, mark(true, ""), None]
        );
    }

    /// A mark that is not exactly `1` or `0` is no answer for that item — it
    /// must not read as "no" by its first character.
    #[test]
    fn a_mark_that_is_not_one_or_zero_is_no_answer() {
        let reply = "1|0.9|疑似密碼\n2|01|有密碼\n3|1有密碼\n4|0 |沒有|真的沒有\n5||空的\n";
        assert_eq!(marks(reply, 5), vec![None, None, None, mark(false, "沒有|真的沒有"), None]);
    }

    #[test]
    fn a_reply_with_no_usable_line_answers_nothing() {
        assert_eq!(marks("我無法判斷這些內容。", 2), vec![None, None]);
        assert_eq!(marks("", 0), Vec::<Option<Mark>>::new());
    }

    #[test]
    fn items_are_numbered_from_one_in_order() {
        assert_eq!(numbered(["甲", "乙"]), "### 1\n甲\n\n### 2\n乙\n\n");
        assert_eq!(numbered(Vec::<&str>::new()), "");
    }

    #[test]
    fn a_kind_without_a_tool_free_call_is_refused_with_its_reason() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        for kind in DispatcherKind::ALL {
            let ToollessTurn::NotApplicable(why) = Vendor::toolless_turn(*kind) else { continue };
            let got = rt.block_on(ask(
                *kind,
                Ask {
                    // Would fail differently if it were started.
                    binary: Path::new("/nonexistent/judge-cli"),
                    agent: "main",
                    note: None,
                    claude: ClaudeModel::QUICK,
                    prompt: "p",
                    deadline: Duration::from_secs(5),
                },
            ));
            assert_eq!(got, Err(Unavailable::NoToolFreeCall(why)), "{kind:?}");
            assert_eq!(got.unwrap_err().to_string(), why);
        }
    }

    /// What a call used is logged under the caller's agent with the caller's
    /// note, also when the call then reports an error.
    #[cfg(unix)]
    #[tokio::test]
    async fn what_a_call_used_is_logged_under_its_agent_with_its_note() {
        let dir = tempfile::tempdir().unwrap();
        let bin = installed_cli(
            dir.path(),
            "#!/usr/bin/env python3\nimport sys,json\nsys.stdin.read()\nprint(json.dumps({'result':'x','is_error':True,'total_cost_usd':0.5}))\n",
        );
        let log = crate::usage::test_capture::start();
        let call = Ask { binary: &bin, agent: "writer", note: Some("why"), claude: ClaudeModel::QUICK, prompt: "p", deadline: Duration::from_secs(30) };
        assert!(matches!(ask(DispatcherKind::Claude, call).await, Err(Unavailable::Failed(_))));
        let seen: Vec<_> = log.seen().into_iter().map(|u| (u.agent, u.vendor, u.note, u.cost_usd)).collect();
        assert_eq!(seen, vec![("writer".to_string(), Vendor::Claude.key(), Some("why"), Some(0.5))]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_call_gets_the_model_the_effort_and_the_prompt_and_its_failure_keeps_its_words() {
        let dir = tempfile::tempdir().unwrap();
        let bin = installed_cli(
            dir.path(),
            "#!/usr/bin/env python3\nimport sys,json\nargs=sys.argv[1:]\nsent=sys.stdin.read()\nassert args[args.index('--tools')+1]=='', args\nprint(json.dumps({'result':args[args.index('--model')+1]+'/'+(args[args.index('--effort')+1] if '--effort' in args else '-')+'/'+sent,'is_error':False}))\n",
        );
        let call = |claude| Ask { binary: &bin, agent: "main", note: Some("t"), claude, prompt: "看這段", deadline: Duration::from_secs(30) };
        assert_eq!(ask(DispatcherKind::Claude, call(ClaudeModel::QUICK)).await, Ok("haiku/-/看這段".to_string()));
        assert_eq!(
            ask(DispatcherKind::Claude, call(ClaudeModel { model: "opus", effort: Some("high") })).await,
            Ok("opus/high/看這段".to_string())
        );
        assert_eq!(ClaudeModel::CAREFUL, ClaudeModel { model: "sonnet", effort: None });
        let missing = Ask { binary: &dir.path().join("missing"), ..call(ClaudeModel::QUICK) };
        match ask(DispatcherKind::Claude, missing).await {
            Err(Unavailable::Failed(ToollessError::Api(m))) => assert!(m.starts_with("process: "), "{m}"),
            other => panic!("a failed start, not {other:?}"),
        }
    }
}
