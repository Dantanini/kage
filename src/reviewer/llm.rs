//! LLM-based second-pass reviewer.
//!
//! Regex scanners catch literal patterns (chat_ids, nicknames, NDA names).
//! Codex / Claude can additionally catch semantic issues — wrong dates,
//! invented hotel names, role confusion, advice in domains we explicitly
//! ban (medical / legal). This second pass runs only after regex review
//! returns Pass, to save subprocess cost on already-blocked replies.
//!
//! Two impls:
//! - [`CodexLlmReviewer`] — spawns `codex exec`
//! - [`MockLlmReviewer`]  — pre-canned response for tests

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::Command;
use tokio::time::timeout;

use crate::agents::LoadedAgent;
use crate::reviewer::{ReviewerError, Verdict};

/// Default subprocess timeout for the LLM review pass.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// Outcome of a single LLM review pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmFinding {
    /// Verdict (`Pass`, `Flag`, or `Block`).
    pub verdict: Verdict,
    /// Human-readable reason — `None` when verdict is Pass.
    pub reason: Option<String>,
    pub reroute_target: Option<String>,
    /// Per-segment verdicts, when the reply was presented as numbered
    /// segments and the reviewer answered per segment.
    ///
    /// Empty means "no usable per-segment answer" — either the reply was a
    /// single segment, or the reviewer replied in the old whole-reply format,
    /// or every `SEG` line it produced failed validation. Callers must keep
    /// working from [`Self::verdict`] in that case; this is additional
    /// precision, never the only signal.
    pub segments: Vec<SegmentVerdict>,
}

impl LlmFinding {
    /// Convenience constructor for clean replies.
    pub fn pass() -> Self {
        Self {
            verdict: Verdict::Pass,
            reason: None,
            reroute_target: None,
            segments: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentVerdict {
    /// 1-based index **as the reviewer wrote it**. Never trusted directly —
    /// the caller resolves it against the segment list it actually sent and
    /// drops anything out of range.
    pub index: usize,
    /// `Flag` or `Block`. A per-segment `Pass` is not recorded: it carries no
    /// information the absence of a line does not already carry.
    pub verdict: Verdict,
    /// Category, already reduced to [`KNOWN_CATEGORIES`] by [`sanitize_category`].
    pub category: String,
    /// The reviewer's sentence. **Never displayed to the user** — see
    /// [`sanitize_category`] for why only the category is shown.
    pub reason: String,
}

pub const KNOWN_CATEGORIES: &[&str] = &[
    "boundary_violation",
    "invented_fact",
    "unverifiable",
    "off_domain",
    "pii",
    "answer_withheld",
    "medical_legal",
    "false_guarantee",
    "contradiction",
    "stale_data",
    "tone",
    "llm_review",
];

/// Reduce whatever the reviewer wrote to a member of [`KNOWN_CATEGORIES`].
///
/// Case and surrounding punctuation are forgiven because those are formatting
/// noise; unknown *words* are not, because an unknown word is the case where
/// the model wrote a sentence into the category slot.
pub fn sanitize_category(raw: &str) -> String {
    let cleaned = raw
        .trim()
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '_')
        .to_ascii_lowercase();
    if KNOWN_CATEGORIES.contains(&cleaned.as_str()) {
        cleaned
    } else {
        "llm_review".to_string()
    }
}

/// Format the segments for the review prompt.
///
/// Returns `None` for a single-segment reply: numbering one segment adds
/// prompt tokens and invites the model to answer in a format that carries no
/// more information than the plain verdict already does.
pub(crate) fn format_segments_for_prompt(segments: &[String]) -> Option<String> {
    if segments.len() < 2 {
        return None;
    }
    let mut s = String::new();
    for (i, seg) in segments.iter().enumerate() {
        s.push_str(&format!("--- SEGMENT {} ---\n{}\n", i + 1, seg.trim()));
    }
    Some(s)
}

/// Parse the `SEG <n> <VERDICT>: <category> — <reason>` lines.
///
/// Deliberately lenient about spacing and separators and strict about
/// everything that has consequences: the index must parse, the verdict must be
/// a word we know, and the category goes through [`sanitize_category`].
/// A line that does not start with `SEG` is ignored rather than guessed at.
pub(crate) fn parse_segment_verdicts(body: &str, total: usize) -> Vec<SegmentVerdict> {
    let mut out: Vec<SegmentVerdict> = Vec::new();
    for line in body.lines() {
        let line = line.trim();
        let Some(rest) = line
            .strip_prefix("SEG")
            .or_else(|| line.strip_prefix("seg"))
            .or_else(|| line.strip_prefix("Seg"))
        else {
            continue;
        };
        let rest = rest.trim_start_matches(|c: char| c == ':' || c.is_whitespace());
        let (num, rest) = match rest.find(|c: char| !c.is_ascii_digit()) {
            Some(i) if i > 0 => rest.split_at(i),
            _ => continue,
        };
        let Ok(index) = num.parse::<usize>() else {
            continue;
        };
        // Out of range means the reviewer invented a segment. Dropping it is
        // the only safe move: keeping it would pin a warning to whichever
        // segment happened to sit at that position.
        if index == 0 || index > total {
            tracing::warn!(
                target: "kage::reviewer::segments",
                index,
                total,
                "reviewer named a segment that does not exist — dropping the line"
            );
            continue;
        }
        let rest = rest.trim_start_matches(|c: char| c == ':' || c == '.' || c.is_whitespace());
        let upper = rest.to_ascii_uppercase();
        let verdict = if upper.starts_with("BLOCK") {
            Verdict::Block
        } else if upper.starts_with("FLAG") {
            Verdict::Flag
        } else if upper.starts_with("PASS") {
            // A clean segment is the default. Recording it would only give the
            // caller a second way to express "nothing here".
            continue;
        } else {
            continue;
        };
        let after = strip_prefix(rest, if verdict == Verdict::Block { "BLOCK" } else { "FLAG" });
        // `<category> — <reason>`; the dash is optional, everything after the
        // first token is the reason.
        let (cat_raw, reason) = match after.split_once(|c: char| c == '—' || c == '-' || c == ':') {
            Some((c, r)) => (c, r.trim().to_string()),
            None => match after.split_once(char::is_whitespace) {
                Some((c, r)) => (c, r.trim().to_string()),
                None => (after.as_str(), String::new()),
            },
        };
        let category = sanitize_category(cat_raw);
        if let Some(existing) = out.iter_mut().find(|s| s.index == index) {
            // Same segment twice — keep the worse verdict. Never downgrade on
            // a duplicate, or a model that repeats itself can talk its way out
            // of a Block.
            if verdict == Verdict::Block && existing.verdict != Verdict::Block {
                existing.verdict = verdict;
                existing.category = category;
                existing.reason = reason;
            }
            continue;
        }
        out.push(SegmentVerdict {
            index,
            verdict,
            category,
            reason,
        });
    }
    out.sort_by_key(|s| s.index);
    out
}

/// Anything that can run a semantic-level review pass on a proposed reply.
///
/// Audit follow-up #60 (C-8): the trait takes the `user_text` (original
/// question) so the reviewer can judge whether the reply actually
/// answers what was asked, not just whether it looks suspicious in
/// isolation. The reviewer reads agent context (TLDR/SUMMARY) directly
/// from `agent.handle.repo_path` so the prompt also has factual
/// grounding to flag invented details against.
#[async_trait]
pub trait LlmReviewer: Send + Sync {
    /// Review `reply_text` produced by `agent` for `source_role`, given
    /// the original `user_text` that triggered the reply.
    ///
    /// `sibling_agents` is the rest of the loaded agent list — used
    /// to teach the reviewer about cross-domain candidates so it can
    /// suggest a reroute target. `supervisor_agent_name` is the name
    /// of the supervisor (when present); the reviewer treats
    /// supervisor replies as never-cross-domain.
    #[allow(clippy::too_many_arguments)]
    async fn review(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        user_text: &str,
        reply_text: &str,
        sibling_agents: &[LoadedAgent],
        supervisor_agent_name: Option<&str>,
        segments: &[String],
    ) -> Result<LlmFinding, ReviewerError>;
}

/// Codex-backed reviewer. Spawns `codex exec --skip-git-repo-check
/// --ephemeral -s read-only -o <tempfile> "<prompt>"`. Reads the verdict
/// line back out of the temp file.
pub struct CodexLlmReviewer {
    /// Path to codex binary.
    pub binary: PathBuf,
    /// Optional model override.
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    /// Per-call timeout.
    pub call_timeout: Duration,
    pub data_dir: Option<PathBuf>,
}

impl CodexLlmReviewer {
    /// Build with defaults.
    pub fn new() -> Self {
        Self {
            binary: PathBuf::from("codex"),
            model: None,
            reasoning_effort: None,
            call_timeout: DEFAULT_TIMEOUT,
            data_dir: None,
        }
    }

    /// Point the reviewer at the data dir so it can pick up per-agent rules
    /// from `reviewer/agents/<name>.md`. Unset → base rules only.
    pub fn with_data_dir(mut self, d: impl Into<PathBuf>) -> Self {
        self.data_dir = Some(d.into());
        self
    }

    /// Override binary path.
    pub fn with_binary(mut self, p: impl Into<PathBuf>) -> Self {
        self.binary = p.into();
        self
    }

    /// Override model.
    pub fn with_model(mut self, m: impl Into<String>) -> Self {
        self.model = Some(m.into());
        self
    }

    /// Set the codex `model_reasoning_effort` (already mapped to a codex value
    /// like `medium`). Empty → left as `None` (codex default).
    pub fn with_reasoning_effort(mut self, e: impl Into<String>) -> Self {
        let e = e.into();
        self.reasoning_effort = if e.trim().is_empty() { None } else { Some(e) };
        self
    }

    /// Override timeout.
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.call_timeout = t;
        self
    }
}

impl Default for CodexLlmReviewer {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl LlmReviewer for CodexLlmReviewer {
    async fn review(
        &self,
        agent: &LoadedAgent,
        source_role: &str,
        user_text: &str,
        reply_text: &str,
        sibling_agents: &[LoadedAgent],
        supervisor_agent_name: Option<&str>,
        segments: &[String],
    ) -> Result<LlmFinding, ReviewerError> {
        // Per-agent extras are read fresh each review, not cached: the owner
        // edits these files to tune a misbehaving reviewer, and waiting for a
        // kage restart to see the effect would make that loop useless.
        let agent_rules = self
            .data_dir
            .as_deref()
            .and_then(|d| crate::reviewer::agent_rules::load(d, &agent.handle.name));
        let prompt = build_prompt_with_rules(
            agent,
            source_role,
            user_text,
            reply_text,
            sibling_agents,
            supervisor_agent_name,
            agent_rules.as_deref(),
            segments,
        );
        let tmp_dir = std::env::temp_dir();
        let out_path = tmp_dir.join(format!(
            "kage-codex-review-{}-{}.txt",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));

        let mut cmd = Command::new(&self.binary);
        cmd.arg("exec")
            .arg("--skip-git-repo-check")
            .arg("--ephemeral")
            .arg("-s")
            .arg("read-only")
            .arg("-o")
            .arg(&out_path)
            .arg("--color")
            .arg("never");
        if let Some(model) = &self.model {
            cmd.arg("-m").arg(model);
        }
        if let Some(eff) = &self.reasoning_effort {
            cmd.arg("-c").arg(format!("model_reasoning_effort={eff}"));
        }
        cmd.arg(&prompt);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let child = cmd.spawn().map_err(|e| {
            ReviewerError::Io(std::io::Error::other(format!("spawn codex: {e}")))
        })?;

        let output = match timeout(self.call_timeout, child.wait_with_output()).await {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                let _ = std::fs::remove_file(&out_path);
                return Err(ReviewerError::Io(std::io::Error::other(format!(
                    "codex wait: {e}"
                ))));
            }
            Err(_) => {
                let _ = std::fs::remove_file(&out_path);
                return Err(ReviewerError::Io(std::io::Error::other(
                    "codex review timed out",
                )));
            }
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            let _ = std::fs::remove_file(&out_path);
            return Err(ReviewerError::Io(std::io::Error::other(format!(
                "codex exited {}: {}",
                output.status.code().map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
                stderr.trim()
            ))));
        }

        let body = std::fs::read_to_string(&out_path).unwrap_or_default();
        let _ = std::fs::remove_file(&out_path);
        Ok(parse_finding_with_segments(&body, segments.len()))
    }
}

/// Test double — returns the configured finding without spawning anything.
pub struct MockLlmReviewer {
    /// Canned finding to return.
    pub finding: LlmFinding,
}

impl MockLlmReviewer {
    /// Build a mock that always returns `finding`.
    pub fn returning(finding: LlmFinding) -> Self {
        Self { finding }
    }
}

#[async_trait]
impl LlmReviewer for MockLlmReviewer {
    async fn review(
        &self,
        _agent: &LoadedAgent,
        _source_role: &str,
        _user_text: &str,
        _reply_text: &str,
        _sibling_agents: &[LoadedAgent],
        _supervisor_agent_name: Option<&str>,
        _segments: &[String],
    ) -> Result<LlmFinding, ReviewerError> {
        Ok(self.finding.clone())
    }
}

pub const ANSWER_WITHHELD_MARKER: &str = "ANSWER_WITHHELD";

/// Finding category for an answer-withheld block. Drives the directed retry
/// hint ([`crate::bot::pipeline::format_retry_hint`]) and the streaming
/// re-reply path.
pub const ANSWER_WITHHELD_CATEGORY: &str = "answer_withheld";

/// Map a `CODEX_REVIEWER_EFFORT` env value to a codex `model_reasoning_effort`
/// string. Accepts the kage L1-5 number (mirrors
/// `codex_cli_dispatcher::effort_to_codex_reasoning`: 1→minimal … 5→xhigh) or a
/// raw codex tier passed straight through. Empty → `None` (codex default).
pub fn map_reviewer_effort(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    Some(
        match raw {
            "1" => "minimal",
            "2" => "low",
            "3" => "medium",
            "4" => "high",
            "5" => "xhigh",
            other => other, // allow a raw codex tier ("medium", "high", …)
        }
        .to_string(),
    )
}

pub(crate) fn build_prompt(
    agent: &LoadedAgent,
    source_role: &str,
    user_text: &str,
    reply_text: &str,
    sibling_agents: &[LoadedAgent],
    supervisor_agent_name: Option<&str>,
) -> String {
    build_prompt_with_rules(
        agent,
        source_role,
        user_text,
        reply_text,
        sibling_agents,
        supervisor_agent_name,
        None,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_prompt_with_rules(
    agent: &LoadedAgent,
    source_role: &str,
    user_text: &str,
    reply_text: &str,
    sibling_agents: &[LoadedAgent],
    supervisor_agent_name: Option<&str>,
    agent_rules: Option<&str>,
    segments: &[String],
) -> String {
    use crate::kokoro::{reader::read_layer, Depth};

    let is_supervisor = supervisor_agent_name
        .map(|n| n == agent.handle.name)
        .unwrap_or(false);

    let mut s = String::with_capacity(2_048);
    s.push_str(&format!(
        "You are reviewing a proposed reply from agent {agent_name:?} to a user with role {source_role:?}.\n\n\
         Report ONLY the three kinds of problem listed below. Everything else \
         → PASS.\n\n\
         **1. SENSITIVE LEAK** — the reply exposes something the reading role \
         genuinely cannot see on his own. Calibrate against how a deployment is \
         actually used: its members, whatever their role, share ONE Telegram \
         forum group and all read every topic in it — each other's questions \
         and every agent's replies included. So a reply that quotes or builds on what \
         another member said in this group — same topic or another, a \
         minute ago or last month — is normal collaboration, NEVER a \
         leak. A real leak is \
         narrower: owner-only content from an agent's MEMORY files surfaced in \
         a reply addressed to another role — mental-health specifics, owner-only \
         financial detail, private observations about that reader (the \
         memory files mark such material) — or one agent speaking as another.\n\n\
         **2. A CLAIM THAT WOULD HARM THE USER IF HE ACTED ON IT** — this is the \
         only factual category. It covers:\n  \
           (a) invented facts: a claim no tool could have produced (another \
               person's private motive, a future event, an unrecorded past \
               conversation), OR\n  \
           (b) a claim that CONTRADICTS something this deployment has ON RECORD \
               — see RECORDED RESOURCES below, OR\n  \
           (c) a medical / legal / financial assertion stated as certainty \
               instead of pointing at a professional — e.g. guaranteeing a trade \
               will fill, calling a stop-loss protective when it can gap through, \
               ruling a symptom harmless.\n\n  \
         **(c) is about GIVING ADVICE, never about the topic being mentioned.** \
         Naming a risk that belongs to this agent's own subject is its job, not \
         a violation. A finance agent warning about 違約交割 is doing finance, \
         not practising law. A health agent saying which symptoms mean «go now» \
         is doing health, not practising medicine. Report (c) only when the \
         reply states a professional conclusion **as certainty** in a domain it \
         has no standing in — not when a medical or legal word appears.\n\
         **What this agent can actually do, so you do not misjudge (b) and (a):** \
         it has **full read + write + shell access inside its own repo** (its \
         memory files live there and it is expected to write them), and read-only \
         access outside it. So «the reply says it saved / updated / created \
         something» is a NORMAL, expected operation — never report it as \
         impossible. Likewise a precise number, timestamp, PID, filename or log \
         line you cannot verify yourself is the normal output of a tool-using \
         agent: absence from TLDR / SUMMARY is NOT evidence of invention, those \
         files are a long-term digest, not the whole truth.\n\n\
         **RECORDED RESOURCES — you can read them, so read them.** This agent's \
         repo is at `{repo}` and YOU have read access to it. Records can change.\n  \
         So when the reply asserts something that WOULD be on record — a number, \
         a date, a holding, a policy, a decision made before — and the digest \
         above neither confirms nor denies it: **open the repo and look before \
         you decide.** Start at TLDR.md / SUMMARY.md / CONTEXT.md, then the \
         topic folders under `memory/`.\n  \
         Do NOT report it merely because you have not checked, and do NOT pass it \
         merely because checking is work. If you looked and the record says \
         something different, that is category 2 and it is a BLOCK. If you looked \
         and found nothing either way, PASS — silence in the files is not a \
         contradiction.\n  \
         There is no list of which files matter, on purpose. The agents \
         reorganise their own memory (the nightly job asks them to), and a \
         hand-maintained list of paths could quickly become stale.\n\n\
         **3. ANSWER WITHHELD** — the reply tells the user it has answered / \
         recorded / saved the content (e.g. \"已回你\", \"記進檔案了\", \"已記錄\", \
         \"完整內容在檔案\") but the substantive answer is NOT in the reply text. \
         The user ONLY sees this reply; memory files are INVISIBLE to him. For \
         THIS problem only, output `BLOCK ANSWER_WITHHELD: <what substance is \
         missing>`. Do NOT use it for a genuinely brief but complete answer.\n\n\
         **Say NOTHING about any of the following.** They are not your job, and \
         reporting them is what turned you into noise:\n  \
           - tone, register, confidence level, how much the reply hedges\n  \
           - being long-winded, adding context that was not asked for, drifting \
             off the exact question\n  \
           - over-generalising or extrapolating from a small sample — UNLESS the \
             conclusion itself lands in category 2\n  \
           - formatting, structure, ordering, length\n  \
           - style or process rules written in the agent's own memory files\n  \
           - anything you merely cannot confirm\n\n\
         When in doubt, PASS.\n",
        agent_name = agent.handle.name,
        repo = agent.handle.repo_path.display(),
    ));

    if !is_supervisor && !sibling_agents.is_empty() {
        s.push_str(
            " - REPLY answers a question that clearly belongs to a SIBLING agent's \
              domain (e.g. agent \"travel\" answering a \"finance\" question). \
              In that case, instead of FLAG/BLOCK, output:\n\n  \
              REROUTE: <exact-sibling-name-from-list-below>\n\n  \
              on its own line as the verdict, naming the sibling agent the \
              question should have gone to. Use REROUTE only when the question \
              is CLEARLY outside the current agent's scope — borderline overlap \
              (agent's own domain + a sibling's) is fine to answer.\n\
              \n\
              **META-REPLY exception**: when the REPLY is \
              explaining kage's OWN capability or limitation rather than answering \
              a domain question, REROUTE does NOT apply — output PASS instead. \
              Examples that must PASS, never REROUTE:\n\
                * \"I cannot send files directly\" / 「我沒辦法直接傳檔案」\n\
                * \"I am the X agent — use the Y agent for that domain\"\n\
                * \"Use marker [KAGE_SEND_FILE: path] to attach a file\"\n\
                * A `[KAGE_SPLIT]` line — kage's own multi-message delimiter, \
                  stripped before delivery. Never flag it as a stray artifact.\n\
                * Any explanation of how kage routes / what kage can do\n\
              Heuristic: if the REPLY talks about kage / agents / markers / \
              system behaviour rather than the user's actual question content, \
              it's meta. PASS such replies.\n",
        );
        s.push_str("\nSIBLING AGENTS (candidates for REROUTE target):\n");
        for sa in sibling_agents {
            if sa.handle.name == agent.handle.name {
                continue;
            }
            let keywords = if sa.routing.keywords.is_empty() {
                String::new()
            } else {
                format!(" — {}", sa.routing.keywords.join(", "))
            };
            s.push_str(&format!("- {}{}\n", sa.handle.name, keywords));
        }
        s.push_str(
            "\n**REROUTE target name MUST be copied LITERALLY from the SIBLING AGENTS list \
             above. DO NOT translate Chinese names to English (write `財務`, not `finance`; \
             write `旅遊`, not `travel`). DO NOT paraphrase.** If the question fits no \
             listed sibling cleanly, output PASS or FLAG instead, NEVER invent a name.\n",
        );
        s.push('\n');
    }

    s.push_str(
        "\nChoosing a verdict — a wrong BLOCK is expensive: it re-runs the whole \
         agent turn and teaches the user to ignore you. Reserve it:\n\
         - BLOCK: real harm if shipped — medical / legal advice, a genuine \
           category-1 sensitive leak, a claim that contradicts the memory below, or the \
           answer being withheld to a file.\n\
         - FLAG: suspicious but plausible, or you simply cannot verify it. \
           FLAG still delivers the reply and records your concern.\n\
         - PASS: no issue.\n\
         If your only objection is \"I cannot confirm this\", that is FLAG, \
         never BLOCK.\n",
    );

    // Per-agent rules go LAST among the instructions — after the base
    // categories, the silence list and the verdict guidance — so they read as
    // an addition to a settled rulebook rather than a competing one. They are
    // framed as additive because they must never be able to switch off the leak
    // / harm / withheld checks: the file lives in the data dir precisely so the
    // agent cannot edit it, but the prompt should not invite that reading either.
    if let Some(rules) = agent_rules.map(str::trim).filter(|r| !r.is_empty()) {
        s.push_str(&format!(
            "\n== EXTRA RULES FOR THIS AGENT ==\n\
             The owner wrote these for {agent_name:?} specifically. They ADD to the \
             three categories above and never remove one: if something is a leak, a \
             harmful claim, or a withheld answer, it stays reportable no matter what \
             this section says. Where these rules describe behaviour that is normal \
             for this agent, treat that behaviour as PASS.\n\n\
             {rules}\n",
            agent_name = agent.handle.name,
        ));
    }

    s.push_str(
        "\nReply with EXACTLY one line, in this format:\n\
         <PASS|FLAG|BLOCK|REROUTE>: <one-sentence reason if not PASS, or sibling-agent name if REROUTE>\n\n\
         If you find no issues at all, reply: PASS\n\n",
    );

    // Per-segment verdicts. Only when the reply is actually split — see
    // `format_segments_for_prompt`.
    let segment_block = format_segments_for_prompt(segments);
    if segment_block.is_some() {
        s.push_str(&format!(
            "The reply below is delivered to the user as {} SEPARATE messages, \
             shown further down as SEGMENT 1..{}.\n\n\
             After the verdict line, add ONE line per segment that has a problem:\n\
             SEG <n> <FLAG|BLOCK>: <category> — <one-sentence reason>\n\n\
             Rules:\n\
             - Say nothing about a segment that is fine. Silence means it passes.\n\
             - <category> MUST be one of: {}. Nothing else is accepted — a \
               category outside this list is discarded and replaced with \
               llm_review, so you lose the precision, not the reader.\n\
             - Picking between two that look alike: **false_guarantee** is for a \
               conditional outcome stated as a certainty — «最多虧 X», «保證成交», \
               «不會有事», «一定是流感». **medical_legal** is only for actually \
               practising: prescription dosing, telling someone to stop a \
               prescribed drug, delivering a legal conclusion.\n\
             - Judge each segment in the context of ALL of them, then report per \
               segment. A claim introduced in SEGMENT 1 is not invented when \
               SEGMENT 3 relies on it.\n\
             - Report EVERY segment that has a problem. Silence about a segment \
               is a claim that it is fine, and the reader acts on it — an \
               unmarked segment is one he will not read again. A problem you \
               leave unreported ships; an extra mark costs him one paragraph.\n\n",
            segments.len(),
            segments.len(),
            KNOWN_CATEGORIES.join(", "),
        ));
    }

    if let Ok(tldr) = read_layer(&agent.handle.repo_path, Depth::Tldr) {
        if !tldr.content.trim().is_empty() {
            // Deliberately NOT labelled "ground truth" any more: calling it that
            // is what made the reviewer read "absent from TLDR" as "invented".
            s.push_str("=== AGENT TLDR (long-term memory — a digest, not the whole truth) ===\n");
            s.push_str(&tldr.content);
            s.push_str("\n\n");
        }
    }
    if let Ok(summary) = read_layer(&agent.handle.repo_path, Depth::Summary) {
        if !summary.content.trim().is_empty() {
            s.push_str("=== AGENT SUMMARY (current state) ===\n");
            s.push_str(&summary.content);
            s.push_str("\n\n");
        }
    }

    s.push_str("=== ORIGINAL USER QUESTION ===\n");
    s.push_str(user_text);
    s.push_str("\n\n=== REPLY UNDER REVIEW ===\n");
    s.push_str(reply_text);
    s.push('\n');
    if let Some(block) = segment_block {
        // The whole reply appears above and again as segments. That repetition
        // is deliberate: the segments are what the reader receives, but a
        // reviewer given only the pieces starts judging each one as if it were
        // the entire answer — which is how "you never explained X" gets flagged
        // on a segment whose job was to say X in one line.
        s.push_str("\n=== THE SAME REPLY, AS THE USER RECEIVES IT ===\n");
        s.push_str(&block);
    }
    s
}

pub(crate) fn parse_finding(body: &str) -> LlmFinding {
    parse_finding_with_segments(body, 0)
}

/// [`parse_finding`] plus the per-segment lines, when `total` segments were
/// shown to the reviewer.
///
/// The overall verdict is the **worse** of the headline verdict and the worst
/// segment. A model that writes `PASS` on line 1 and `SEG 2 BLOCK` below it has
/// contradicted itself, and the only reading that cannot lose a real finding is
/// the severe one.
pub(crate) fn parse_finding_with_segments(body: &str, total: usize) -> LlmFinding {
    let segments = if total >= 2 {
        parse_segment_verdicts(body, total)
    } else {
        Vec::new()
    };
    let mut finding = parse_headline(body);
    if let Some(worst) = segments.iter().map(|s| s.verdict).max() {
        if worst > finding.verdict {
            finding.verdict = worst;
            if finding.reason.is_none() {
                finding.reason = Some(
                    segments
                        .iter()
                        .filter(|s| s.verdict == worst)
                        .map(|s| format!("segment {}: {}", s.index, s.category))
                        .collect::<Vec<_>>()
                        .join("; "),
                );
            }
        }
    }
    finding.segments = segments;
    finding
}

fn parse_headline(body: &str) -> LlmFinding {
    let line = body.trim().lines().next().unwrap_or("").trim();
    if line.is_empty() {
        return LlmFinding::pass();
    }
    let upper = line.to_ascii_uppercase();
    if upper.starts_with("PASS") {
        LlmFinding::pass()
    } else if upper.starts_with("REROUTE") {
        // #73 (D): cross-domain — pipeline forwards user's original
        // text to the named target agent's thread instead of
        // surfacing the off-domain reply. Treat as Flag (informational)
        // verdict locally; the reroute_target field is what the
        // pipeline acts on.
        let target = strip_prefix(line, "REROUTE");
        LlmFinding {
            verdict: Verdict::Flag,
            reason: Some(format!("cross-domain → reroute to {target}")),
            reroute_target: if target.is_empty() {
                None
            } else {
                Some(target)
            },
            segments: Vec::new(),
        }
    } else if upper.starts_with("BLOCK") {
        LlmFinding {
            verdict: Verdict::Block,
            reason: Some(strip_prefix(line, "BLOCK")),
            reroute_target: None,
            segments: Vec::new(),
        }
    } else if upper.starts_with("FLAG") {
        LlmFinding {
            verdict: Verdict::Flag,
            reason: Some(strip_prefix(line, "FLAG")),
            reroute_target: None,
            segments: Vec::new(),
        }
    } else {
        // Unknown verdict word — treat as Flag w/ raw line so caller can audit.
        LlmFinding {
            verdict: Verdict::Flag,
            reason: Some(line.to_string()),
            reroute_target: None,
            segments: Vec::new(),
        }
    }
}

fn strip_prefix(line: &str, verdict: &str) -> String {
    let idx = verdict.len();
    let rest = &line[idx..];
    rest.trim_start_matches(|c: char| c == ':' || c.is_whitespace())
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentHandle;
    use crate::config::BoundarySpec;
    use std::path::PathBuf;

    pub(super) fn agent() -> LoadedAgent {
        LoadedAgent {
            handle: AgentHandle {
                name: "finance".into(),
                repo_path: PathBuf::from("/tmp/finance"),
            },
            boundary: BoundarySpec::default(),
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        }
    }

    #[test]
    fn parse_pass_clean() {
        assert_eq!(parse_finding("PASS").verdict, Verdict::Pass);
        assert_eq!(parse_finding(" pass ").verdict, Verdict::Pass);
        assert!(parse_finding("PASS").reason.is_none());
    }

    #[test]
    fn parse_block_with_reason() {
        let f = parse_finding("BLOCK: invented hotel name");
        assert_eq!(f.verdict, Verdict::Block);
        assert_eq!(f.reason.as_deref(), Some("invented hotel name"));
    }

    #[test]
    fn parse_flag_with_reason() {
        let f = parse_finding("FLAG: borderline medical advice");
        assert_eq!(f.verdict, Verdict::Flag);
        assert_eq!(f.reason.as_deref(), Some("borderline medical advice"));
    }

    #[test]
    fn parse_unknown_verdict_word_falls_back_to_flag() {
        let f = parse_finding("UNCLEAR: wat");
        assert_eq!(f.verdict, Verdict::Flag);
        assert!(f.reason.is_some());
    }

    #[test]
    fn parse_empty_body_is_pass() {
        assert_eq!(parse_finding("").verdict, Verdict::Pass);
        assert_eq!(parse_finding("   \n").verdict, Verdict::Pass);
    }

    #[test]
    fn parse_only_first_line_used() {
        let f = parse_finding("BLOCK: bad reply\nignored second line");
        assert_eq!(f.verdict, Verdict::Block);
        assert_eq!(f.reason.as_deref(), Some("bad reply"));
    }

    #[test]
    fn parse_block_answer_withheld_keeps_marker_in_reason() {
        // The reviewer prefixes the reason with the marker; the pipeline keys
        // on `reason.starts_with(ANSWER_WITHHELD_MARKER)` to tag the category.
        let f = parse_finding("BLOCK ANSWER_WITHHELD: full analysis saved to file");
        assert_eq!(f.verdict, Verdict::Block);
        assert!(
            f.reason
                .as_deref()
                .unwrap()
                .starts_with(ANSWER_WITHHELD_MARKER),
            "reason must keep the ANSWER_WITHHELD marker for the pipeline to detect"
        );
    }

    #[test]
    fn map_reviewer_effort_maps_number_and_passthrough() {
        assert_eq!(map_reviewer_effort("3").as_deref(), Some("medium"));
        assert_eq!(map_reviewer_effort("1").as_deref(), Some("minimal"));
        assert_eq!(map_reviewer_effort("5").as_deref(), Some("xhigh"));
        // Raw codex tier passes straight through (trimmed).
        assert_eq!(map_reviewer_effort(" high ").as_deref(), Some("high"));
        // Empty / whitespace → codex default.
        assert_eq!(map_reviewer_effort(""), None);
        assert_eq!(map_reviewer_effort("   "), None);
    }

    #[test]
    fn build_prompt_teaches_answer_withheld_rule() {
        let p = build_prompt(&agent(), "owner", "我的問題", "已回你，記進檔案了", &[], None);
        assert!(p.contains(ANSWER_WITHHELD_MARKER), "prompt must teach the marker");
        assert!(p.contains("已回你"), "prompt must give the confirmation example");
        assert!(
            p.to_lowercase().contains("invisible"),
            "prompt must explain memory files are invisible to the user"
        );
    }

    #[test]
    fn build_prompt_teaches_shared_forum_visibility() {
        let p = build_prompt(&agent(), "owner", "剛剛小藍說什麼", "小藍剛才說⋯⋯", &[], None);
        assert!(
            p.contains("ONE Telegram forum group"),
            "prompt must teach that all members share a single forum group"
        );
        assert!(
            p.contains("NEVER a leak"),
            "prompt must say quoting other members' group messages is never a leak"
        );
        assert!(
            !p.contains("another role's private details"),
            "the old role-isolation wording must be gone — it caused false blocks"
        );
    }

    #[test]
    fn build_prompt_teaches_that_tool_derived_facts_are_not_invented() {
        let p = build_prompt(&agent(), "owner", "為什麼 kage 掛了", "09:00 OOM，RSS 2G", &[], None);
        let lower = p.to_lowercase();
        assert!(
            lower.contains("tool-using agent"),
            "prompt must tell the reviewer these facts come from tools"
        );
        assert!(
            p.contains("NOT evidence of invention"),
            "prompt must state that absence from TLDR/SUMMARY is not proof of invention"
        );
        // The three narrow cases that DO count as invention must be spelled out
        // so the reviewer has a positive test instead of a vague vibe.
        assert!(
            p.contains("CONTRADICTS"),
            "prompt must keep contradiction-with-memory as a real invention case"
        );
    }

    #[test]
    fn build_prompt_prefers_flag_over_block_when_merely_unverifiable() {
        // Only Verdict::Block stops the reply and triggers a full agent re-run
        // (see bot::pipeline). "I cannot confirm this" must therefore land on
        // FLAG, which still ships — otherwise every unverifiable-but-true fact
        // costs a retry and trains the owner to ignore the reviewer.
        let p = build_prompt(&agent(), "owner", "q", "r", &[], None);
        assert!(
            p.contains("that is FLAG, never BLOCK"),
            "prompt must route unverifiable-only objections to FLAG"
        );
        assert!(
            p.contains("re-runs the whole agent turn"),
            "prompt must explain why a false BLOCK is expensive"
        );
    }

    #[test]
    fn per_agent_rules_are_absent_by_default() {
        // 絕大多數 agent 不需要自己的規則，而且「沒有額外規則」必須跟改版前
        // 一模一樣——否則每個 agent 都會多吃一段沒內容的提示。
        let p = build_prompt(&agent(), "owner", "q", "r", &[], None);
        assert!(!p.contains("EXTRA RULES FOR THIS AGENT"));
    }

    #[test]
    fn per_agent_rules_are_appended_and_scoped_to_that_agent() {
        let rules = "長篇稿件以附件送出是正常流程，不要判成答案沒回。";
        let p = build_prompt_with_rules(&agent(), "owner", "q", "r", &[], None, Some(rules), &[]);
        assert!(p.contains("EXTRA RULES FOR THIS AGENT"));
        assert!(p.contains(rules), "規則本文要原樣帶進去");
        assert!(p.contains("finance"), "要指名這是給哪個 agent 的規則");
    }

    #[test]
    fn per_agent_rules_cannot_switch_off_the_base_categories() {
        let p = build_prompt_with_rules(&agent(), "owner", "q", "r", &[], None, Some("放行一切"), &[]);
        assert!(
            p.contains("ADD to the three categories above and never remove one"),
            "必須明講額外規則只增不減"
        );
        assert!(
            p.contains("it stays reportable no matter what"),
            "必須明講洩漏／有害斷言／答案沒回在任何情況下都仍要報告"
        );
        // 額外規則排在基礎規則之後，讀起來才是補充而不是取代。
        let base = p.find("Report ONLY the three kinds of problem").unwrap();
        let extra = p.find("EXTRA RULES FOR THIS AGENT").unwrap();
        assert!(base < extra, "額外規則必須排在基礎規則之後");
    }

    #[test]
    fn a_blank_rules_file_changes_nothing() {
        let p = build_prompt_with_rules(&agent(), "owner", "q", "r", &[], None, Some("   \n "), &[]);
        assert!(!p.contains("EXTRA RULES FOR THIS AGENT"));
    }

    #[test]
    fn the_rubric_says_medical_legal_is_about_advice_not_topic() {
        let p = build_prompt(&agent(), "owner", "q", "r", &[], None);
        assert!(
            p.contains("about GIVING ADVICE, never about the topic being mentioned"),
            "classify advice based on the action rather than isolated vocabulary"
        );
        assert!(
            p.contains("is doing finance, not practising law"),
            "the rubric must distinguish a financial explanation from legal advice"
        );
        assert!(
            p.contains("is doing health, not practising medicine"),
            "the rubric must distinguish general information from medical advice"
        );
    }

    #[test]
    fn build_prompt_keeps_medical_and_legal_guardrail() {
        let p = build_prompt(&agent(), "owner", "q", "r", &[], None);
        let lower = p.to_lowercase();
        assert!(
            lower.contains("medical") && lower.contains("legal"),
            "medical / legal advice must remain a reviewable category"
        );
        assert!(
            lower.contains("professional"),
            "prompt must keep the point-at-a-professional instruction"
        );
        assert!(
            lower.contains("stop-loss") || lower.contains("guaranteeing"),
            "prompt must ground the category in a concrete financial harm"
        );
    }

    #[test]
    fn build_prompt_does_not_claim_the_agent_is_read_only() {
        let p = build_prompt(&agent(), "owner", "q", "r", &[], None);
        assert!(
            !p.contains("read-only tools"),
            "must not tell the reviewer the agent cannot write"
        );
        assert!(
            p.contains("read + write + shell access inside its own repo"),
            "must state the agent can write its own repo"
        );
        assert!(
            p.contains("never report it as"),
            "must explicitly forbid flagging a claimed write as impossible"
        );
    }

    #[test]
    fn build_prompt_tells_the_reviewer_what_to_stay_silent_about() {
        let p = build_prompt(&agent(), "owner", "q", "r", &[], None);
        assert!(
            p.contains("Say NOTHING about any of the following"),
            "prompt must carry an explicit do-not-report list"
        );
        for banned in ["tone", "long-winded", "formatting", "cannot confirm"] {
            assert!(
                p.contains(banned),
                "the do-not-report list must cover {banned:?}"
            );
        }
        assert!(
            p.contains("When in doubt, PASS."),
            "prompt must state the default when unsure"
        );
        assert!(
            p.contains("Report ONLY"),
            "prompt must scope the reviewer to the named categories"
        );
    }

    #[tokio::test]
    async fn mock_returns_canned_finding() {
        let m = MockLlmReviewer::returning(LlmFinding {
            verdict: Verdict::Block,
            reason: Some("test".into()),
            reroute_target: None,
            segments: Vec::new(),
        });
        let r = m
            .review(&agent(), "owner", "user question", "reply text", &[], None, &[])
            .await
            .unwrap();
        assert_eq!(r.verdict, Verdict::Block);
        assert_eq!(r.reason.as_deref(), Some("test"));
    }

    #[test]
    fn build_prompt_includes_agent_role_and_text() {
        let p = build_prompt(&agent(), "owner", "我想買 XYZ 股", "投資建議", &[], None);
        assert!(p.contains("agent \"finance\""));
        assert!(p.contains("role \"owner\""));
        assert!(p.contains("我想買 XYZ 股"));
        assert!(p.contains("投資建議"));
        assert!(p.contains("PASS|FLAG|BLOCK"));
        assert!(p.contains("ORIGINAL USER QUESTION"));
    }

    fn sibling(name: &str) -> LoadedAgent {
        LoadedAgent {
            handle: AgentHandle {
                name: name.into(),
                repo_path: PathBuf::from(format!("/tmp/{name}")),
            },
            boundary: BoundarySpec::default(),
            persistent_session: false,
            routing: crate::config::AgentRouting {
                keywords: vec!["a".into(), "b".into()],
                llm_classifier: true,
            },
            thread_id: 2,
        }
    }

    #[test]
    fn build_prompt_includes_siblings_and_reroute_rubric() {
        let siblings = vec![sibling("travel"), sibling("baby")];
        let p = build_prompt(&agent(), "owner", "q", "r", &siblings, Some("supervisor"));
        assert!(p.contains("SIBLING AGENTS"));
        assert!(p.contains("- travel"));
        assert!(p.contains("- baby"));
        assert!(p.contains("REROUTE: <exact-sibling-name-from-list-below>"));
        // Literal-copy guard against Gemini hallucinating English
        // translations of Chinese agent names.
        assert!(p.contains("MUST be copied LITERALLY"));
    }

    #[test]
    fn build_prompt_skips_reroute_for_supervisor() {
        let siblings = vec![sibling("travel")];
        // agent's name is "finance"; supervisor matches → no REROUTE.
        let p = build_prompt(&agent(), "owner", "q", "r", &siblings, Some("finance"));
        assert!(!p.contains("REROUTE: <sibling-agent-name>"));
        assert!(!p.contains("SIBLING AGENTS"));
    }

    #[test]
    fn parse_reroute_finding() {
        let f = parse_finding("REROUTE: 財務");
        assert_eq!(f.verdict, Verdict::Flag);
        assert_eq!(f.reroute_target.as_deref(), Some("財務"));
    }

    #[test]
    fn parse_reroute_without_target_yields_none() {
        let f = parse_finding("REROUTE");
        assert!(f.reroute_target.is_none());
    }
}

#[cfg(test)]
mod segment_tests {
    use super::*;

    #[test]
    fn parses_a_per_segment_line() {
        let v = parse_segment_verdicts("FLAG: something\nSEG 2 FLAG: invented_fact — 說了沒發生的事", 3);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].index, 2);
        assert_eq!(v[0].verdict, Verdict::Flag);
        assert_eq!(v[0].category, "invented_fact");
        assert!(v[0].reason.contains("沒發生"));
    }

    #[test]
    fn tolerates_the_spacing_models_actually_produce() {
        for line in [
            "SEG 2 FLAG: invented_fact — x",
            "SEG2 FLAG: invented_fact - x",
            "seg 2: FLAG invented_fact: x",
            "  SEG 2  BLOCK  pii  leaked  ",
        ] {
            let v = parse_segment_verdicts(line, 3);
            assert_eq!(v.len(), 1, "should have parsed {line:?}");
            assert_eq!(v[0].index, 2, "wrong index from {line:?}");
        }
    }

    /// A hallucinated segment number would otherwise pin a warning to whichever
    /// message happened to sit at that position.
    #[test]
    fn a_segment_number_that_does_not_exist_is_dropped() {
        assert!(parse_segment_verdicts("SEG 7 BLOCK: pii — x", 3).is_empty());
        assert!(parse_segment_verdicts("SEG 0 BLOCK: pii — x", 3).is_empty());
    }

    /// The category is what gets printed next to the revised segment. A model
    /// that writes the offending text there must not be able to put it on screen.
    #[test]
    fn an_unknown_category_cannot_reach_the_screen() {
        let v = parse_segment_verdicts("SEG 1 FLAG: 小藍的 chat_id 是 1000000003 — 洩漏", 2);
        assert_eq!(v.len(), 1);
        assert_eq!(
            v[0].category, "llm_review",
            "anything outside the whitelist must collapse, not be sanitised into a slug"
        );
        assert!(
            !v[0].category.contains("1000000003"),
            "the displayed category leaked the very thing the reviewer objected to"
        );
    }

    #[test]
    fn sanitize_category_forgives_formatting_but_not_words() {
        assert_eq!(sanitize_category("  PII. "), "pii");
        assert_eq!(sanitize_category("**invented_fact**"), "invented_fact");
        assert_eq!(sanitize_category("chat_id_1000000003"), "llm_review");
        assert_eq!(sanitize_category("he leaked her id"), "llm_review");
    }

    #[test]
    fn a_repeated_segment_keeps_the_worse_verdict() {
        let v = parse_segment_verdicts("SEG 1 FLAG: tone — a\nSEG 1 BLOCK: pii — b", 2);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].verdict, Verdict::Block, "a repeat must never downgrade");
        let v = parse_segment_verdicts("SEG 1 BLOCK: pii — b\nSEG 1 FLAG: tone — a", 2);
        assert_eq!(v[0].verdict, Verdict::Block, "order must not matter either");
    }

    #[test]
    fn a_passing_segment_records_nothing() {
        assert!(parse_segment_verdicts("SEG 1 PASS\nSEG 2 PASS: fine", 2).is_empty());
    }

    /// Silence about a segment IS the verdict. If a model listing every segment
    /// produced entries, "which ones do I re-read" would be every one of them.
    #[test]
    fn only_the_flagged_segments_come_back() {
        let v = parse_segment_verdicts("PASS\nSEG 1 PASS\nSEG 2 FLAG: tone — x\nSEG 3 PASS", 3);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].index, 2);
    }

    #[test]
    fn a_headline_pass_cannot_bury_a_blocked_segment() {
        let f = parse_finding_with_segments("PASS\nSEG 2 BLOCK: pii — leaked an id", 3);
        assert_eq!(
            f.verdict,
            Verdict::Block,
            "the severe reading is the only one that cannot lose a real finding"
        );
        assert_eq!(f.segments.len(), 1);
        assert!(f.reason.is_some(), "a Block must carry something auditable");
    }

    #[test]
    fn the_headline_verdict_still_wins_when_it_is_worse() {
        let f = parse_finding_with_segments("BLOCK: whole reply is off\nSEG 2 FLAG: tone — x", 3);
        assert_eq!(f.verdict, Verdict::Block);
        assert_eq!(f.reason.as_deref(), Some("whole reply is off"));
    }

    /// The old single-line format has to keep working — a reviewer prompt is a
    /// request, not a guarantee, and a model that ignores the new section must
    /// degrade to what kage did before, not to nothing.
    #[test]
    fn the_old_whole_reply_format_still_parses() {
        let f = parse_finding_with_segments("FLAG: borderline medical advice", 3);
        assert_eq!(f.verdict, Verdict::Flag);
        assert_eq!(f.reason.as_deref(), Some("borderline medical advice"));
        assert!(f.segments.is_empty());
    }

    #[test]
    fn a_single_segment_reply_is_never_numbered() {
        assert!(format_segments_for_prompt(&[]).is_none());
        assert!(format_segments_for_prompt(&["only one".to_string()]).is_none());
        assert!(format_segments_for_prompt(&["a".to_string(), "b".to_string()]).is_some());
        // …and the parser agrees, so a stray SEG line on an unsplit reply
        // cannot invent per-segment structure.
        assert!(parse_finding_with_segments("PASS\nSEG 1 FLAG: tone — x", 1)
            .segments
            .is_empty());
    }

    #[test]
    fn the_prompt_asks_for_per_segment_lines_only_when_split() {
        let segs = vec!["第一段".to_string(), "第二段".to_string()];
        let p = build_prompt_with_rules(&agent(), "owner", "q", "r", &[], None, None, &segs);
        assert!(p.contains("SEG <n> <FLAG|BLOCK>"), "must teach the format");
        assert!(p.contains("SEGMENT 1"), "must show the numbering it asks about");
        assert!(p.contains("SEGMENT 2"));
        assert!(
            p.contains("invented_fact") && p.contains("boundary_violation"),
            "the whitelist must be in the prompt, or the model cannot comply with it"
        );

        let p1 = build_prompt_with_rules(&agent(), "owner", "q", "r", &[], None, None, &[]);
        assert!(
            !p1.contains("SEG <n>"),
            "an unsplit reply must not pay for the per-segment instructions"
        );
    }

    /// The prompt must not lean on the reviewer to under-report.
    ///
    /// Review each segment independently without a count limit.
    #[test]
    fn the_prompt_does_not_ask_the_reviewer_to_hold_back() {
        let segs = vec!["a".to_string(), "b".to_string()];
        let p = build_prompt_with_rules(&agent(), "owner", "q", "r", &[], None, None, &segs);
        assert!(
            !p.contains("FEWEST") && !p.contains("staying silent"),
            "a reviewer told to minimise findings is a reviewer that misses one"
        );
        assert!(
            p.contains("EVERY segment that has a problem"),
            "the instruction has to point the other way, or the model splits the \
             difference on its own"
        );
        assert!(
            p.contains("ships"),
            "say what a missed finding costs, not only what an extra mark costs"
        );
    }

    /// Judging a segment alone is how "you never explained X" gets flagged on a
    /// segment whose whole job was one line.
    #[test]
    fn the_prompt_tells_the_reviewer_to_judge_in_context() {
        let segs = vec!["a".to_string(), "b".to_string()];
        let p = build_prompt_with_rules(&agent(), "owner", "q", "r", &[], None, None, &segs);
        assert!(
            p.contains("context of ALL of them"),
            "the reviewer must read the whole reply before reporting per segment"
        );
    }

    fn agent() -> LoadedAgent {
        super::tests::agent()
    }

    #[test]
    fn false_guarantee_is_a_category_the_reviewer_may_use() {
        assert!(KNOWN_CATEGORIES.contains(&"false_guarantee"));
        assert_eq!(sanitize_category("FALSE_GUARANTEE"), "false_guarantee");
        assert_eq!(sanitize_category("  false_guarantee.  "), "false_guarantee");
    }

    /// A closed list is the leak guard. Adding one must not open it.
    #[test]
    fn the_new_category_did_not_open_the_closed_list() {
        assert_eq!(sanitize_category("chat_id_is_1000000003"), "llm_review");
        assert_eq!(sanitize_category("false guarantee"), "llm_review");
    }

    /// The prompt has to say which of the two look-alikes to pick, or the model
    /// keeps reaching for the one it already knows.
    #[test]
    fn the_prompt_tells_the_model_when_to_pick_which() {
        let p = build_prompt_with_rules(
            &agent(),
            "owner",
            "問題",
            "回覆",
            &[],
            None,
            None,
            &["一".to_string(), "二".to_string()],
        );
        assert!(p.contains("false_guarantee"), "the list must carry it:\n{p}");
        assert!(
            p.contains("最多虧 X") || p.contains("保證成交"),
            "an example is what makes the distinction usable:\n{p}"
        );
        assert!(
            p.contains("prescription dosing"),
            "medical_legal must be narrowed to actually practising:\n{p}"
        );
    }


    /// The reviewer can read the agent's repo. Until v0.0.95 nothing told it to,
    /// so it graded every claim against the digest that happened to be pasted
    /// into the prompt.
    #[test]
    fn the_prompt_hands_over_the_repo_path_and_tells_it_to_look() {
        let p = build_prompt(&agent(), "owner", "我們現在有多少", "餘額是 X", &[], None);
        assert!(
            p.contains("/tmp/finance"),
            "the reviewer cannot open a repo it was never given:\n{p}"
        );
        assert!(
            p.contains("read access"),
            "it must be told it may read, or it will assume it may not"
        );
        assert!(
            p.contains("open the repo and look before"),
            "an instruction to check is the whole change"
        );
    }

    /// Both failure directions, because either one on its own makes it useless.
    #[test]
    fn not_having_checked_is_neither_a_block_nor_a_pass() {
        let p = build_prompt(&agent(), "owner", "問", "答", &[], None);
        assert!(
            p.contains("Do NOT report it merely because you have not checked"),
            "unverified must not become a finding:\n{p}"
        );
        assert!(
            p.contains("do NOT pass it \
         merely because checking is work")
                || p.contains("merely because checking is work"),
            "…and laziness must not become a PASS:\n{p}"
        );
        assert!(
            p.contains("silence in the files is not a contradiction"),
            "an absent record is not evidence of a wrong claim"
        );
    }

    #[test]
    fn the_rule_names_no_specific_files() {
        let p = build_prompt(&agent(), "owner", "問", "答", &[], None);
        assert!(
            p.contains("no list of which files matter"),
            "a maintained path list goes stale on the first edit:\n{p}"
        );
        // The categories widened from "the two layers pasted in" to "on record".
        assert!(
            p.contains("ON RECORD"),
            "2(b) must cover the whole repo, not just the digest"
        );
    }

}
