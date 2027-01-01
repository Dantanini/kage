
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, FixedOffset};
use tracing::warn;

use crate::agents::LoadedAgent;
use crate::bot::dispatcher::AgentDispatcher;
use crate::bot::effort::EffortLevel;
use crate::config::DispatcherKind;

use super::scheduler::{resolve_dispatcher_for, DispatcherFactory, OverrideCache};

/// The model kage renders reports with. sonnet is the mid-tier Claude alias —
/// strong enough for faithful typesetting without burning flagship budget on a
/// formatting pass.
pub const RENDER_MODEL: &str = "sonnet";
/// The language a report is typeset in when `reply_language` names none.
pub const DEFAULT_LANGUAGE: &str = "繁體中文";

/// Outcome of a render attempt. Deliberately NOT a `Result` at the fire path's
/// boundary: rendering is best-effort, so the driver always returns a value the
/// scheduler can audit — never an error that could abort the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderResult {
    /// HTML rendered + written. `rel_path` is repo-relative (for the audit +
    /// briefs index feel); `abs_path` is what the scheduler feeds to
    /// `send_document`.
    Rendered {
        rel_path: String,
        /// Absolute path on disk for the TG upload.
        abs_path: PathBuf,
    },
    /// Rendering failed at a non-fatal step; carries a short reason for the
    /// `warn!` + audit row (`kind = render_html`, `ok = false`).
    Failed(String),
}

pub fn render_prompt(content: &str, language: &str) -> String {
    format!(
        "你是排版引擎。把下面的報告內容轉成一份完整、自包含（無外部資源）的 HTML 文件，\
{language}，行動裝置優先。設計語言：Claude/Anthropic 風格——米白背景(#faf9f5 系)、\
深炭文字、赤陶/珊瑚色(#d97757 系)重點、大量留白、圓角卡片、清晰的表格樣式、\
系統無襯線字體搭配標題襯線感。內容忠實呈現不增刪事實，可重排結構讓人類好讀\
（摘要置頂、表格化、重點色標）。對含義不明的代號、括號註記、縮寫：保留原樣，\
禁止解讀、改寫或重新格式化其數值（例如不要幫不明數字加千分位或補單位）。\
禁止使用任何工具——直接在回覆中輸出 HTML。只輸出 HTML，從 <!DOCTYPE html> 開始，\
不要 markdown 圍欄、不要任何解說文字。\n\n=== 報告內容 ===\n{content}"
    )
}

/// Clean + validate a model's render response. Pure — unit-tested directly.
///
/// - Strips a wrapping markdown fence (```` ```html ```` … ```` ``` ````) if the
///   model added one despite the instruction not to.
/// - Trims surrounding whitespace.
/// - Validates the result starts with `<!doctype` or `<html` (case-insensitive).
///
/// Returns the cleaned HTML on success, or an error reason (used verbatim in the
/// audit row) when the output isn't HTML.
pub fn clean_rendered_html(raw: &str) -> Result<String, String> {
    let mut s = raw.trim();

    // Strip an outer ```html / ``` fence if present. Only the outermost pair is
    // removed: drop the first line (the opening fence + optional lang tag) and
    // everything from the last ``` onward.
    if s.starts_with("```") {
        s = match s.find('\n') {
            Some(nl) => s[nl + 1..].trim(),
            None => "",
        };
        if let Some(close) = s.rfind("```") {
            s = s[..close].trim();
        }
    }

    let head = s.trim_start().to_ascii_lowercase();
    if head.starts_with("<!doctype") || head.starts_with("<html") {
        Ok(s.trim().to_string())
    } else {
        let preview: String = s.chars().take(40).collect();
        Err(format!("render output is not HTML (starts with {preview:?})"))
    }
}

/// Repo-relative path for a job's rendered HTML report, fired at `started_tw`
/// (Taiwan wall-clock). Mirrors the single-shot cron brief path but with a
/// `-report.html` suffix so the HTML sits beside the job's markdown briefs.
/// Pure so the filename contract is unit-testable.
pub fn report_html_path(job_name: &str, started_tw: DateTime<FixedOffset>) -> String {
    let date = started_tw.format("%Y-%m-%d");
    let time = started_tw.format("%H%M");
    let safe: String = job_name
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' { c } else { '-' })
        .collect();
    crate::kokoro::repo_files::brief_rel(&date.to_string(), &format!("{time}-{safe}-report.html"))
}

/// `rel` itself when nothing is there yet under `root`, else the first free
/// `<stem>-2.html`, `<stem>-3.html`, … — so two reports of one turn (same job
/// name, same start minute) land in two files instead of the later one
/// replacing the earlier.
pub fn free_report_path(root: &std::path::Path, rel: String) -> String {
    if !root.join(&rel).exists() {
        return rel;
    }
    let stem = rel.strip_suffix(".html").unwrap_or(&rel);
    (2..)
        .map(|n| format!("{stem}-{n}.html"))
        .find(|c| !root.join(c).exists())
        .expect("an unbounded range always yields a free name")
}

/// Drive one report render: resolve the sonnet dispatcher at fire time (reusing
/// [`resolve_dispatcher_for`] + the shared override cache), run a single
/// ephemeral render turn under `agent`'s identity, clean + validate the HTML,
/// and write it under `agent`'s repo. Every failure maps to
/// [`RenderResult::Failed`] — this never errors into the caller.
///
/// `Bot`-free + audit-free so it can be unit-tested with a `MockDispatcher`
/// (as the `fallback`) and a tempdir agent. The scheduler wraps it to do the
/// TG `send_document` + the `render_html` audit rows.
///
/// `render_model`: per-job override for the rendering model (`None` → the
/// [`RENDER_MODEL`] default, sonnet). Rendering is mechanical formatting —
/// cheap tier by default — but the operator can pin a heavier model per job.
#[allow(clippy::too_many_arguments)]
pub async fn render_html_report(
    content: &str,
    job_name: &str,
    agent: &LoadedAgent,
    effort: EffortLevel,
    started_tw: DateTime<FixedOffset>,
    render_model: Option<&str>,
    language: &str,
    fallback: &Arc<dyn AgentDispatcher>,
    factory: Option<&DispatcherFactory>,
    cache: &OverrideCache,
) -> RenderResult {
    // Fire-time (Claude, <render_model|sonnet>) resolution — same
    // factory/cache path the per-job + per-stage overrides use. No factory
    // (tests / minimal setups) → fail-open to the router `fallback`.
    let dispatcher = resolve_dispatcher_for(
        DispatcherKind::Claude,
        render_model.unwrap_or(RENDER_MODEL),
        fallback,
        factory,
        cache,
    )
    .await;

    let prompt = render_prompt(content, language);
    let resp = match dispatcher
        .dispatch_ephemeral(agent, "owner", &prompt, effort)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return RenderResult::Failed(format!("render dispatch failed: {e}"));
        }
    };

    let html = match clean_rendered_html(&resp.text) {
        Ok(h) => h,
        Err(reason) => return RenderResult::Failed(reason),
    };

    if let Err(reason) = verify_render_fidelity(content, &html) {
        return RenderResult::Failed(format!("fidelity gate: {reason}"));
    }

    // One turn may render several reports under the same job name and start
    // time (each over-long mid-turn piece, then the ending): never overwrite.
    let rel_path = free_report_path(&agent.handle.repo_path, report_html_path(job_name, started_tw));
    let abs_path = agent.handle.repo_path.join(&rel_path);
    if let Some(dir) = abs_path.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            return RenderResult::Failed(format!("briefs dir create failed: {e}"));
        }
    }
    if let Err(e) = std::fs::write(&abs_path, html.as_bytes()) {
        return RenderResult::Failed(format!("html write failed: {e}"));
    }
    warn_if_absent(&abs_path);
    RenderResult::Rendered { rel_path, abs_path }
}

/// Extract the human-visible text of an HTML document: drop `<style>` /
/// `<script>` blocks (CSS pixel values and the like are not content), strip
/// all tags (attributes go with them), unescape entities, normalise
/// thousands separators and unicode minus so numeric comparison is stable.
fn visible_text_normalized(html: &str) -> String {
    static BLOCK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?is)<(style|script)[^>]*>.*?</(style|script)>")
            .expect("static regex compiles")
    });
    static TAG: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"<[^>]+>").expect("static regex compiles")
    });
    let no_blocks = BLOCK.replace_all(html, " ");
    let text = TAG.replace_all(&no_blocks, " ").to_string();
    // Minimal entity handling for the characters that matter to numbers.
    text.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace(',', "")
        .replace('−', "-")
}

fn numeric_tokens(text: &str) -> Vec<String> {
    static NUMBER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\d+(?:\.\d+)?").expect("static regex compiles")
    });
    NUMBER.find_iter(text).map(|m| m.as_str().to_string()).collect()
}

pub fn verify_render_fidelity(source: &str, html: &str) -> Result<(), String> {
    let src_text = source.replace(',', "").replace('−', "-");
    let rendered = visible_text_normalized(html);

    let src_tokens: std::collections::HashSet<String> =
        numeric_tokens(&src_text).into_iter().collect();
    let rendered_tokens: std::collections::HashSet<String> =
        numeric_tokens(&rendered).into_iter().collect();

    let missing: Vec<&String> = src_tokens.difference(&rendered_tokens).collect();
    if !missing.is_empty() {
        let mut m: Vec<String> = missing.iter().map(|s| s.to_string()).collect();
        m.sort();
        return Err(format!("來源數字未出現在渲染結果：{}", m.join("、")));
    }
    let novel: Vec<String> = rendered_tokens
        .difference(&src_tokens)
        .filter(|t| t.chars().filter(|c| c.is_ascii_digit()).count() >= 3)
        .cloned()
        .collect();
    if !novel.is_empty() {
        let mut n = novel;
        n.sort();
        return Err(format!("渲染結果出現來源沒有的數字：{}", n.join("、")));
    }
    Ok(())
}

/// Belt-and-braces: if the file somehow vanished between write and return (a
/// racing external cleanup), warn so the send-side failure has context. Never
/// changes the outcome.
fn warn_if_absent(path: &std::path::Path) {
    if !path.exists() {
        warn!(
            target: "kage::cron",
            path = %path.display(),
            "rendered html missing immediately after write"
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

    // --- pure: render_prompt ------------------------------------------------

    #[test]
    fn render_prompt_embeds_content_and_design_contract() {
        let p = render_prompt("今日淨值 100 萬", DEFAULT_LANGUAGE);
        assert!(p.contains("=== 報告內容 ===\n今日淨值 100 萬"));
        assert!(p.contains("<!DOCTYPE html>"), "must instruct DOCTYPE start");
        assert!(p.contains("#faf9f5") && p.contains("#d97757"), "Claude palette pinned");
        assert!(p.contains("只輸出 HTML"), "output-only contract present");
    }

    #[test]
    fn render_prompt_asks_for_the_language_it_is_given() {
        assert!(render_prompt("x", DEFAULT_LANGUAGE).contains("繁體中文，行動裝置優先"));
        let english = render_prompt("x", "英文");
        assert!(english.contains("英文，行動裝置優先") && !english.contains("繁體中文"), "{english}");
    }

    // --- pure: clean_rendered_html -----------------------------------------

    #[test]
    fn clean_strips_html_fence() {
        let raw = "```html\n<!DOCTYPE html><html><body>hi</body></html>\n```";
        let out = clean_rendered_html(raw).unwrap();
        assert!(out.starts_with("<!DOCTYPE html>"));
        assert!(!out.contains("```"), "fence stripped");
    }

    #[test]
    fn clean_strips_bare_fence() {
        let raw = "```\n<html><body>hi</body></html>\n```";
        let out = clean_rendered_html(raw).unwrap();
        assert!(out.starts_with("<html>"));
    }

    #[test]
    fn clean_accepts_doctype_case_insensitive_with_whitespace() {
        let raw = "   <!doctype HTML>\n<html></html>  ";
        let out = clean_rendered_html(raw).unwrap();
        assert!(out.starts_with("<!doctype HTML>"));
    }

    #[test]
    fn clean_rejects_non_html() {
        // A prose reply (model ignored the "only HTML" instruction).
        let err = clean_rendered_html("這是報告的排版結果：\n- 淨值 100 萬").unwrap_err();
        assert!(err.contains("not HTML"), "{err}");
        // A fenced-but-non-html block is still rejected.
        assert!(clean_rendered_html("```\njust text\n```").is_err());
    }

    // --- pure: report_html_path --------------------------------------------

    #[test]
    fn report_path_uses_taiwan_time_and_sanitizes_name() {
        let started = tw("2026-07-17T09:10:00+08:00");
        // CJK is_alphanumeric() is true in Rust, so the name is preserved; the
        // path uses Taiwan wall-clock (0910) and the -report.html suffix.
        let p = report_html_path("財務月報", started);
        assert_eq!(p, "memory/briefs/2026-07-17/0910-財務月報-report.html");
        // A name with spaces / slashes is sanitized to '-'.
        let p2 = report_html_path("a b/c", started);
        assert_eq!(p2, "memory/briefs/2026-07-17/0910-a-b-c-report.html");
    }

    // --- driver: success + non-fatal failure -------------------------------

    #[tokio::test]
    async fn render_success_writes_html_file() {
        let dir = tempfile::tempdir().unwrap();
        let agent = agent_in(dir.path());
        // Mock stands in for the resolved sonnet dispatcher (no factory → the
        // router fallback IS the mock).
        let fallback: Arc<dyn AgentDispatcher> =
            Arc::new(MockDispatcher::returning("<!DOCTYPE html><html><body>報告</body></html>"));
        let cache: OverrideCache = Mutex::new(HashMap::new());

        let out = render_html_report(
            "原始報告內容",
            "財務月報",
            &agent,
            EffortLevel::L3,
            tw("2026-07-17T09:10:00+08:00"),
            None,
            DEFAULT_LANGUAGE,
            &fallback,
            None,
            &cache,
        )
        .await;

        match out {
            RenderResult::Rendered { rel_path, abs_path } => {
                assert_eq!(rel_path, "memory/briefs/2026-07-17/0910-財務月報-report.html");
                assert!(abs_path.exists(), "html file written");
                let body = std::fs::read_to_string(&abs_path).unwrap();
                assert!(body.starts_with("<!DOCTYPE html>"));
            }
            RenderResult::Failed(r) => panic!("expected Rendered, got Failed({r})"),
        }
    }

    #[tokio::test]
    async fn two_reports_of_one_turn_land_in_two_files() {
        let dir = tempfile::tempdir().unwrap();
        let agent = agent_in(dir.path());
        let fallback: Arc<dyn AgentDispatcher> =
            Arc::new(MockDispatcher::returning("<!DOCTYPE html><html><body>報告</body></html>"));
        let cache: OverrideCache = Mutex::new(HashMap::new());
        let mut paths = Vec::new();
        for _ in 0..2 {
            let out = render_html_report(
                "原始報告內容", "財務月報", &agent, EffortLevel::L3,
                tw("2026-07-17T09:10:00+08:00"), None, DEFAULT_LANGUAGE, &fallback, None, &cache,
            )
            .await;
            match out {
                RenderResult::Rendered { abs_path, .. } => paths.push(abs_path),
                RenderResult::Failed(r) => panic!("Failed({r})"),
            }
        }
        assert_ne!(paths[0], paths[1], "同工作名同開始時間的第二份不能蓋掉第一份");
        assert!(paths[0].exists() && paths[1].exists());
    }

    /// Dispatcher whose ephemeral dispatch always fails — proves a failed
    /// render stick yields `Failed` (non-fatal) and writes no file, so the
    /// caller's already-sent text report is unaffected.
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
                message: "boom: sonnet unavailable".into(),
            })
        }
        fn model_label(&self) -> String {
            "fail-model".into()
        }
    }

    #[tokio::test]
    async fn render_dispatch_failure_is_non_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let agent = agent_in(dir.path());
        let fallback: Arc<dyn AgentDispatcher> = Arc::new(FailingMock);
        let cache: OverrideCache = Mutex::new(HashMap::new());

        let out = render_html_report(
            "原始報告內容",
            "財務月報",
            &agent,
            EffortLevel::L3,
            tw("2026-07-17T09:10:00+08:00"),
            None,
            DEFAULT_LANGUAGE,
            &fallback,
            None,
            &cache,
        )
        .await;

        match out {
            RenderResult::Failed(reason) => assert!(reason.contains("render dispatch failed"), "{reason}"),
            RenderResult::Rendered { .. } => panic!("dispatch failed, must not report Rendered"),
        }
        // No brief dir / html file was created on the failure path.
        assert!(
            !dir.path().join("memory/briefs/2026-07-17").exists(),
            "no file written when render dispatch fails"
        );
    }

    #[tokio::test]
    async fn render_non_html_output_is_non_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let agent = agent_in(dir.path());
        // Model returns prose, not HTML → validation rejects it.
        let fallback: Arc<dyn AgentDispatcher> =
            Arc::new(MockDispatcher::returning("抱歉，這是純文字回覆而非 HTML"));
        let cache: OverrideCache = Mutex::new(HashMap::new());

        let out = render_html_report(
            "原始報告內容",
            "財務月報",
            &agent,
            EffortLevel::L3,
            tw("2026-07-17T09:10:00+08:00"),
            None,
            DEFAULT_LANGUAGE,
            &fallback,
            None,
            &cache,
        )
        .await;

        assert!(matches!(out, RenderResult::Failed(_)));
        assert!(!dir.path().join("memory/briefs/2026-07-17").exists());
    }

    #[test]
    fn report_patterns_are_cached_across_calls() {
        let src = include_str!("render.rs");
        let helpers = src.split_once("fn visible_text_normalized(").unwrap().1
            .split_once("pub fn verify_render_fidelity(").unwrap().0;
        let production: String = helpers.lines().map(|l| l.split("//").next().unwrap()).collect();
        let needle = ["LazyLock", "::new("].concat();
        assert_eq!(production.matches(&needle).count(), 3);
    }

    #[test]
    fn fidelity_gate_passes_faithful_reformat() {
        let src = "樣本 2,468 → 12 通過；年增 +11.2% < 15% 門檻；預算 NT$2,000,000";
        // Renderer reformatted 2,468 → 2468 and re-ordered — still faithful.
        let html = "<!DOCTYPE html><html><body><style>body{margin:16px}</style>\
            <ol><li>預算 NT$2000000</li><li>2468 → 12</li><li>+11.2%（門檻 15%）</li></ol></body></html>";
        assert!(verify_render_fidelity(src, html).is_ok());
    }

    #[test]
    fn fidelity_gate_rejects_missing_source_number() {
        let src = "下限 76，上限 >85";
        let html = "<!DOCTYPE html><html><body>下限 76</body></html>"; // 85 遺失
        let err = verify_render_fidelity(src, html).unwrap_err();
        assert!(err.contains("85"), "{err}");
    }

    #[test]
    fn fidelity_gate_rejects_fabricated_number() {
        // The rehearsal case: (11506) reinterpreted as 11,506 —— comma is
        // normalised away so THAT survives, but a genuinely novel >=3-digit
        // number (like an invented count) must fail.
        let src = "6 月報表(11506)全部更新";
        let html = "<!DOCTYPE html><html><body>6 月報表(11506)全部更新，共 1962 筆</body></html>";
        let err = verify_render_fidelity(src, html).unwrap_err();
        assert!(err.contains("1962"), "{err}");
    }

    #[test]
    fn fidelity_gate_ignores_list_numbering_and_css() {
        let src = "只有一個數字 500";
        // <ol> numbering (1, 2) 與 CSS 數值都不該觸發 novel 檢查。
        let html = "<!DOCTYPE html><html><head><style>.c{padding:24px;border-radius:12px}</style></head>\
            <body><ol><li>第一點 500</li><li>第二點</li></ol></body></html>";
        assert!(verify_render_fidelity(src, html).is_ok());
    }
}
