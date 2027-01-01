
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use tokio::sync::Mutex;

/// One captured failure from a `/broadcast` run.
#[derive(Clone, Debug)]
pub struct BroadcastError {
    /// Agent the dispatch was aimed at.
    pub agent_name: String,
    /// Agent's TG forum thread id (for diagnostics in the HTML view).
    pub thread_id: i64,
    /// The body the owner broadcasted.
    pub broadcast_body: String,
    /// Dispatcher error (e.g. codex exited with 1 + giant Cloudflare HTML).
    /// `None` when the dispatch succeeded but posting back to the thread
    /// failed — the agent's reply went nowhere.
    pub dispatch_err: Option<String>,
    /// TG `send_message` error when posting the agent's reply (or the
    /// dispatch-error message) to the agent's thread. `None` when post
    /// succeeded.
    pub post_err: Option<String>,
    /// When this entry was captured (UTC). Used for TTL.
    pub ts: DateTime<Utc>,
}

/// In-memory pool of broadcast errors awaiting a "查看完整錯誤" click.
///
/// Cloning the handle is cheap (Arc refcount bump). The inner map is
/// guarded by an async Mutex so the callback handler can `.await`
/// while reading.
#[derive(Clone)]
pub struct BroadcastErrorPool {
    inner: Arc<Mutex<HashMap<String, BroadcastError>>>,
    counter: Arc<AtomicU64>,
    /// TTL for entries — older than this and they're purged on next
    /// insert. Default 1h is plenty of time for the owner to click,
    /// short enough that the pool never grows unbounded.
    ttl: Duration,
}

impl BroadcastErrorPool {
    /// Empty pool with the default 1-hour TTL.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            counter: Arc::new(AtomicU64::new(0)),
            ttl: Duration::hours(1),
        }
    }

    /// Test helper — override the TTL for unit tests that need to
    /// exercise expiry without sleeping for an hour.
    #[cfg(test)]
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            counter: Arc::new(AtomicU64::new(0)),
            ttl,
        }
    }

    /// Insert `err`, return the short id that the View button will
    /// echo back as `callback_data`. Side-effect: purges entries older
    /// than [`Self::ttl`] so the pool stays small.
    pub async fn insert(&self, err: BroadcastError) -> String {
        let id = format!("{:x}", self.counter.fetch_add(1, Ordering::Relaxed));
        let cutoff = Utc::now() - self.ttl;
        let mut guard = self.inner.lock().await;
        guard.retain(|_, e| e.ts > cutoff);
        guard.insert(id.clone(), err);
        id
    }

    /// Look up a previously-inserted error by id. Returns `None` for
    /// unknown ids (e.g. user clicks a button from a broadcast that
    /// already aged out, or the daemon restarted).
    pub async fn get(&self, id: &str) -> Option<BroadcastError> {
        self.inner.lock().await.get(id).cloned()
    }

    /// Current pool size (mostly for tests / diagnostics).
    pub async fn len(&self) -> usize {
        self.inner.lock().await.len()
    }
}

impl Default for BroadcastErrorPool {
    fn default() -> Self {
        Self::new()
    }
}

/// Inline-keyboard callback payload. Wire format (under TG's 64-byte
/// limit): `bce:<id>` — short hex id is enough since the pool stores
/// the full record server-side.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum BroadcastErrorCallback {
    /// Owner pressed the "查看完整錯誤" button for `id`.
    View { id: String },
}

impl BroadcastErrorCallback {
    /// Serialize for the inline button's `callback_data` field.
    pub fn to_data(&self) -> String {
        match self {
            BroadcastErrorCallback::View { id } => format!("bce:{id}"),
        }
    }

    /// Parse a callback_data string. Returns `None` for anything that
    /// isn't a broadcast-error callback (caller should treat as "not
    /// for us" and let other handlers try).
    pub fn from_data(data: &str) -> Option<Self> {
        let id = data.strip_prefix("bce:")?;
        if id.is_empty() {
            return None;
        }
        Some(BroadcastErrorCallback::View {
            id: id.to_string(),
        })
    }
}

/// Minimal HTML escape — only the 5 chars that matter inside text and
/// attribute context. Used by [`render_html`] before substituting any
/// untrusted strings (agent name, body, error blobs) into the
/// template.
fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Render a fixed-format HTML view of one broadcast failure. The HTML
/// is self-contained (inline CSS, no external assets) so it works as a
/// TG document attachment that opens in any browser.
///
/// Format is intentionally fixed (template substitution, no LLM):
/// header band shows what failed + when + what was broadcast; two
/// `<pre>` blocks show the dispatch error and (optional) post-to-thread
/// error verbatim, with HTML-escaped content.
pub fn render_html(err: &BroadcastError) -> String {
    let local_ts = err
        .ts
        .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
        .format("%Y-%m-%d %H:%M:%S %z")
        .to_string();
    let agent = esc(&err.agent_name);
    let body = esc(&err.broadcast_body);
    let dispatch_section = match err.dispatch_err.as_deref() {
        Some(d) if !d.is_empty() => format!(
            "<h3>Dispatch error</h3>\n<pre>{}</pre>",
            esc(d)
        ),
        _ => String::from("<h3>Dispatch error</h3>\n<p class=\"none\">（無 — dispatch 成功了，失敗在 post-to-thread 階段）</p>"),
    };
    let post_section = match err.post_err.as_deref() {
        Some(p) if !p.is_empty() => format!(
            "<h3>Post-to-thread error</h3>\n<pre>{}</pre>",
            esc(p)
        ),
        _ => String::from("<h3>Post-to-thread error</h3>\n<p class=\"none\">（無 — post 成功了）</p>"),
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="zh-TW">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>kage broadcast 失敗 · {agent}</title>
<style>
  body {{ font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang TC", "Microsoft JhengHei", sans-serif;
         padding: 1em; max-width: 900px; margin: 0 auto; color: #222; line-height: 1.5; }}
  h2 {{ margin: 0 0 .3em 0; }}
  .header {{ background: #fee; padding: 1em 1.2em; border-left: 4px solid #d33; border-radius: 4px; margin-bottom: 1em; }}
  .field {{ margin: .35em 0; }}
  .label {{ font-weight: 600; color: #555; display: inline-block; min-width: 7em; }}
  .body-quote {{ background: #fff; padding: .5em .8em; border: 1px solid #eee; border-radius: 3px;
                font-family: ui-monospace, "SF Mono", Consolas, monospace; font-size: .92em; white-space: pre-wrap; }}
  h3 {{ margin-top: 1.4em; color: #444; }}
  pre {{ background: #f4f4f4; padding: 1em; border-radius: 4px;
        overflow-x: auto; white-space: pre-wrap; word-break: break-word;
        font-family: ui-monospace, "SF Mono", Consolas, monospace; font-size: .85em; }}
  .none {{ color: #888; font-style: italic; }}
  footer {{ margin-top: 2em; padding-top: 1em; border-top: 1px solid #eee; color: #999; font-size: .85em; }}
</style>
</head>
<body>
<div class="header">
  <h2>📛 kage broadcast 失敗 · {agent}</h2>
  <div class="field"><span class="label">時間</span>{ts}</div>
  <div class="field"><span class="label">thread_id</span>{tid}</div>
  <div class="field"><span class="label">廣播內容</span></div>
  <div class="body-quote">{body}</div>
</div>
{dispatch_section}
{post_section}
<footer>由 kage 在 broadcast 失敗時自動產生，固定 HTML 模板（無 LLM）。</footer>
</body>
</html>"#,
        agent = agent,
        ts = local_ts,
        tid = err.thread_id,
        body = body,
        dispatch_section = dispatch_section,
        post_section = post_section,
    )
}

/// Render a successful agent reply that's too long to fit in a single
/// Telegram message (TG cap is 4096 chars; we send anything over a safe
/// threshold via this HTML attachment instead). Same template family as
/// [`render_html`] for visual consistency — owner sees one design
/// language whether they're looking at an error or a long reply.
///
/// For reliable delivery: > 1000
/// chars → HTML attachment. (Threshold tuned higher at the call site
/// since we'd rather keep short replies inline.)
pub fn render_long_reply_html(
    agent_name: &str,
    model: &str,
    effort_name: &str,
    effort_level: u8,
    broadcast_body: &str,
    reply_text: &str,
    ts: DateTime<Utc>,
) -> String {
    let local_ts = ts
        .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
        .format("%Y-%m-%d %H:%M:%S %z")
        .to_string();
    let char_count = reply_text.chars().count();
    let agent_e = esc(agent_name);
    let model_e = esc(model);
    let effort_e = esc(effort_name);
    let body_e = esc(broadcast_body);
    let reply_e = esc(reply_text);
    format!(
        r#"<!DOCTYPE html>
<html lang="zh-TW">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>kage broadcast 回覆 · {agent}</title>
<style>
  body {{ font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang TC", "Microsoft JhengHei", sans-serif;
         padding: 1em; max-width: 900px; margin: 0 auto; color: #222; line-height: 1.6; }}
  h2 {{ margin: 0 0 .3em 0; }}
  .header {{ background: #eef6ff; padding: 1em 1.2em; border-left: 4px solid #3a78d8; border-radius: 4px; margin-bottom: 1em; }}
  .field {{ margin: .35em 0; }}
  .label {{ font-weight: 600; color: #555; display: inline-block; min-width: 7em; }}
  .body-quote {{ background: #fff; padding: .5em .8em; border: 1px solid #dde7f3; border-radius: 3px;
                font-family: ui-monospace, "SF Mono", Consolas, monospace; font-size: .92em; white-space: pre-wrap; }}
  h3 {{ margin-top: 1.4em; color: #444; }}
  .reply {{ background: #fafafa; padding: 1em 1.2em; border-radius: 4px;
           white-space: pre-wrap; word-break: break-word; font-size: .96em; }}
  footer {{ margin-top: 2em; padding-top: 1em; border-top: 1px solid #eee; color: #999; font-size: .85em; }}
</style>
</head>
<body>
<div class="header">
  <h2>💬 kage broadcast 回覆 · {agent}</h2>
  <div class="field"><span class="label">時間</span>{ts}</div>
  <div class="field"><span class="label">model</span>{model} · effort {effort} (L{level})</div>
  <div class="field"><span class="label">回覆長度</span>{count} 字（超過 TG 單則 4096 字上限，改 HTML 附件）</div>
  <div class="field"><span class="label">廣播內容</span></div>
  <div class="body-quote">{body}</div>
</div>
<h3>Agent 回覆</h3>
<div class="reply">{reply}</div>
<footer>由 kage 在 agent 回覆超過 TG 單則上限時自動產生，固定 HTML 模板（無 LLM）。</footer>
</body>
</html>"#,
        agent = agent_e,
        ts = local_ts,
        model = model_e,
        effort = effort_e,
        level = effort_level,
        count = char_count,
        body = body_e,
        reply = reply_e,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_error() -> BroadcastError {
        BroadcastError {
            agent_name: "學習".to_string(),
            thread_id: 160,
            broadcast_body: "請整理你的記憶".to_string(),
            dispatch_err: Some("codex exited with 1: <html>cloudflare</html>".to_string()),
            post_err: None,
            ts: Utc::now(),
        }
    }

    #[tokio::test]
    async fn insert_and_get_roundtrip() {
        let pool = BroadcastErrorPool::new();
        let err = sample_error();
        let id = pool.insert(err.clone()).await;
        let got = pool.get(&id).await.expect("get should hit");
        assert_eq!(got.agent_name, err.agent_name);
        assert_eq!(got.thread_id, err.thread_id);
        assert_eq!(got.dispatch_err, err.dispatch_err);
    }

    #[tokio::test]
    async fn ttl_purges_stale_entries_on_next_insert() {
        let pool = BroadcastErrorPool::with_ttl(Duration::milliseconds(50));
        let mut stale = sample_error();
        stale.ts = Utc::now() - Duration::milliseconds(200);
        // We cheat — write the stale entry directly so the TTL clock is the
        // controlled variable, not insert ordering.
        {
            let mut guard = pool.inner.lock().await;
            guard.insert("stale".to_string(), stale);
        }
        assert_eq!(pool.len().await, 1);
        // Now an actual insert — should purge the stale one.
        let id = pool.insert(sample_error()).await;
        let snap = pool.inner.lock().await;
        assert_eq!(snap.len(), 1, "stale entry should be gone");
        assert!(snap.contains_key(&id));
        assert!(!snap.contains_key("stale"));
    }

    #[tokio::test]
    async fn get_missing_returns_none() {
        let pool = BroadcastErrorPool::new();
        assert!(pool.get("nope").await.is_none());
    }

    #[tokio::test]
    async fn ids_are_unique_under_concurrent_insert() {
        let pool = BroadcastErrorPool::new();
        let mut handles = Vec::new();
        for _ in 0..50 {
            let p = pool.clone();
            handles.push(tokio::spawn(async move {
                p.insert(sample_error()).await
            }));
        }
        let mut ids = Vec::new();
        for h in handles {
            ids.push(h.await.unwrap());
        }
        let unique: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), 50);
    }

    #[test]
    fn callback_roundtrip() {
        let cb = BroadcastErrorCallback::View { id: "a3f".to_string() };
        assert_eq!(cb.to_data(), "bce:a3f");
        assert_eq!(BroadcastErrorCallback::from_data("bce:a3f"), Some(cb));
    }

    #[test]
    fn callback_rejects_non_broadcast_data() {
        assert!(BroadcastErrorCallback::from_data("eff_a:foo").is_none());
        assert!(BroadcastErrorCallback::from_data("").is_none());
        assert!(BroadcastErrorCallback::from_data("bce:").is_none());
    }

    #[test]
    fn render_html_escapes_untrusted_input() {
        let err = BroadcastError {
            agent_name: "<script>alert(1)</script>".to_string(),
            thread_id: 42,
            broadcast_body: "hello & goodbye".to_string(),
            dispatch_err: Some("error: <html><body>x</body></html>".to_string()),
            post_err: None,
            ts: Utc::now(),
        };
        let html = render_html(&err);
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;"));
        assert!(html.contains("hello &amp; goodbye"));
        assert!(html.contains("&lt;html&gt;"));
    }

    #[test]
    fn render_html_handles_post_err_only() {
        let err = BroadcastError {
            agent_name: "財務".to_string(),
            thread_id: 3,
            broadcast_body: "test".to_string(),
            dispatch_err: None,
            post_err: Some("Bad Request: chat not found".to_string()),
            ts: Utc::now(),
        };
        let html = render_html(&err);
        assert!(html.contains("dispatch 成功了"));
        assert!(html.contains("Bad Request: chat not found"));
    }

    #[test]
    fn render_long_reply_html_contains_reply_and_metadata() {
        let reply = "這是長回覆…".repeat(800); // ~4000+ chars
        let html = render_long_reply_html(
            "學習",
            "gpt-5",
            "medium",
            3,
            "請列出本月學習計畫",
            &reply,
            Utc::now(),
        );
        assert!(html.contains("學習"));
        assert!(html.contains("gpt-5"));
        assert!(html.contains("medium"));
        assert!(html.contains("L3"));
        assert!(html.contains("請列出本月學習計畫"));
        assert!(html.contains("這是長回覆…"));
        assert!(html.contains("字（超過 TG"));
    }

    #[test]
    fn render_long_reply_html_escapes_xss() {
        let html = render_long_reply_html(
            "<img src=x onerror=alert(1)>",
            "gpt-5",
            "high",
            5,
            "<script>",
            "</script><h1>pwn</h1>",
            Utc::now(),
        );
        assert!(!html.contains("<img src=x onerror"));
        assert!(!html.contains("</script><h1>pwn"));
        assert!(html.contains("&lt;img src=x onerror"));
        assert!(html.contains("&lt;/script&gt;&lt;h1&gt;pwn"));
    }
}
