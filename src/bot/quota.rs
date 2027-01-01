
use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

/// Cache keys. One per vendor that reports limits; a vendor absent from this
/// list simply renders no suffix.
pub const VENDOR_CLAUDE: &str = "claude";
/// See [`VENDOR_CLAUDE`].
pub const VENDOR_CODEX: &str = "codex";

pub const LOW_WATER_PERCENT: f32 = 20.0;

/// One quota window (a 5-hour bucket, a weekly bucket, …).
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaWindow {
    /// Short label for the tag — `5h`, `週`.
    pub label: String,
    /// How much of the window is **left**, 0–100. This is what the user asked
    /// to see; vendors report the opposite, so both adapters invert.
    pub remaining_percent: f32,
    /// Unix seconds when the window resets, when the vendor says.
    pub resets_at: Option<i64>,
}

impl QuotaWindow {
    /// `5h 90%`, or `⚠️ 5h 12%` once the window is running out.
    ///
    /// The marker rides in the tag because the tag is already on screen every
    /// turn — no extra message, no extra notification. The one-shot notice
    /// ([`take_pending_notice`]) is what actually pings him; this is the
    /// ambient reminder that stays until the window resets.
    pub fn render(&self) -> String {
        let warn = if self.is_low() { "⚠️ " } else { "" };
        match self.reset_label() {
            Some(t) => format!("{warn}{} {:.0}% ↻{t}", self.label, self.remaining_percent),
            None => format!("{warn}{} {:.0}%", self.label, self.remaining_percent),
        }
    }

    pub fn reset_label(&self) -> Option<String> {
        let at = self.resets_at?;
        let taipei = chrono::FixedOffset::east_opt(8 * 3600)?;
        let t = chrono::DateTime::from_timestamp(at, 0)?.with_timezone(&taipei);
        Some(if self.spans_days() {
            t.format("%m-%d").to_string()
        } else {
            t.format("%H:%M").to_string()
        })
    }

    /// True for windows measured in days — `週`, `日`, `3日`.
    fn spans_days(&self) -> bool {
        self.label.ends_with('週') || self.label.ends_with('日')
    }

    /// Below the line set by [`LOW_WATER_PERCENT`].
    pub fn is_low(&self) -> bool {
        self.remaining_percent < LOW_WATER_PERCENT
    }
}

/// Everything one vendor told us about the account's remaining quota.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct QuotaSnapshot {
    /// Ordered shortest-window-first, because that is the one that bites next.
    pub windows: Vec<QuotaWindow>,
}

impl QuotaSnapshot {
    pub fn tag_lines(&self) -> String {
        if self.windows.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        for w in &self.windows {
            out.push('\n');
            out.push_str(&w.render());
        }
        out
    }

    /// The window closest to running out, when any is below [`LOW_WATER_PERCENT`].
    pub fn lowest_below_water(&self) -> Option<&QuotaWindow> {
        self.windows
            .iter()
            .filter(|w| w.remaining_percent < LOW_WATER_PERCENT)
            .min_by(|a, b| a.remaining_percent.total_cmp(&b.remaining_percent))
    }
}

pub fn from_claude(info: &serde_json::Value) -> Option<QuotaSnapshot> {
    let windows_obj = info.get("unifiedWindows")?.as_object()?;
    // Fixed order: the 5-hour bucket empties first, so it leads.
    const ORDER: &[(&str, &str)] = &[("five_hour", "5h"), ("seven_day", "週")];
    let mut windows = Vec::new();
    for (key, label) in ORDER {
        let Some(w) = windows_obj.get(*key) else {
            continue;
        };
        let Some(util) = w.get("utilization").and_then(serde_json::Value::as_f64) else {
            continue;
        };
        windows.push(QuotaWindow {
            label: (*label).to_string(),
            remaining_percent: ((1.0 - util) * 100.0).clamp(0.0, 100.0) as f32,
            resets_at: w.get("resetsAt").and_then(serde_json::Value::as_i64),
        });
    }
    if windows.is_empty() {
        return None;
    }
    Some(QuotaSnapshot { windows })
}

/// Read codex's `account/rateLimits/updated` params.
///
/// Shape taken from the rollout files codex writes under `~/.codex/sessions`:
///
/// ```json
/// { "rate_limits": { "primary": { "used_percent": 25.0,
///                                 "window_minutes": 10080,
///                                 "resets_at": 1893805200 } } }
/// ```
///
/// `window_minutes` names the bucket, so a future codex window (daily, hourly)
/// labels itself instead of silently rendering as the wrong one.
pub fn from_codex(params: &serde_json::Value) -> Option<QuotaSnapshot> {
    let limits = params
        .get("rateLimits")
        .or_else(|| params.get("rate_limits"))
        .unwrap_or(params);
    let mut windows = Vec::new();
    for key in ["primary", "secondary"] {
        let Some(w) = limits.get(key) else { continue };
        let Some(used) = first_number(w, &["usedPercent", "used_percent"]) else {
            continue;
        };
        let minutes = first_number(
            w,
            &["windowDurationMins", "window_duration_mins", "windowMinutes", "window_minutes"],
        )
        .unwrap_or(0.0) as i64;
        windows.push(QuotaWindow {
            label: window_label(minutes),
            remaining_percent: (100.0 - used).clamp(0.0, 100.0) as f32,
            resets_at: first_number(w, &["resetsAt", "resets_at"]).map(|v| v as i64),
        });
    }
    if windows.is_empty() {
        return None;
    }
    windows.sort_by_key(|w| window_rank(&w.label));
    Some(QuotaSnapshot { windows })
}

/// First of `keys` present on `v` and readable as a number.
///
/// Both spellings are accepted on purpose: the app-server speaks camelCase
/// over JSON-RPC while the rollout files on disk are snake_case, and kage
/// reads whichever it is handed. Guessing one from the other is exactly the
/// mistake that made codex show `額度` for three days.
fn first_number(v: &serde_json::Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|k| v.get(*k).and_then(serde_json::Value::as_f64))
}

/// Minutes → the label the tag shows.
fn window_label(minutes: i64) -> String {
    match minutes {
        10080 => "週".to_string(),
        1440 => "日".to_string(),
        300 => "5h".to_string(),
        60 => "1h".to_string(),
        0 => "額度".to_string(),
        m if m % 1440 == 0 => format!("{}日", m / 1440),
        m if m % 60 == 0 => format!("{}h", m / 60),
        m => format!("{m}分"),
    }
}

/// Shortest window first — that is the one about to bite.
fn window_rank(label: &str) -> u8 {
    match label {
        "1h" => 0,
        "5h" => 1,
        "日" => 2,
        "週" => 3,
        _ => 4,
    }
}

/// Last-known snapshot per vendor. Process-global because the tag is built in
/// the pipeline while the numbers arrive in the dispatchers, and threading a
/// handle through every dispatcher for a decorative suffix is not worth it.
fn cache() -> &'static RwLock<HashMap<String, QuotaSnapshot>> {
    static CACHE: OnceLock<RwLock<HashMap<String, QuotaSnapshot>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Notices waiting to be delivered, keyed by vendor.
fn pending() -> &'static RwLock<HashMap<String, String>> {
    static PENDING: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
    PENDING.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Store what a vendor just told us, and queue a one-shot notice for any
/// window that **just now** fell below [`LOW_WATER_PERCENT`].
///
/// One-shot on purpose: once a window is low it stays low for hours, and
/// warning on every turn would be loudest exactly when he is working hardest.
/// The crossing is the news; the `⚠️` in the tag carries the rest.
pub fn record(vendor: &str, snapshot: QuotaSnapshot) {
    let crossed = {
        let previous = latest(vendor);
        crossing(previous.as_ref(), &snapshot)
    };
    if let Ok(mut map) = cache().write() {
        map.insert(vendor.to_string(), snapshot);
    }
    if let Some(text) = crossed
        && let Ok(mut p) = pending().write()
    {
        p.insert(vendor.to_string(), text);
    }
}

/// The notice for a window that was fine (or unseen) and is now low.
///
/// `None` when nothing crossed — including when it was *already* low, which is
/// what stops the repeat.
fn crossing(previous: Option<&QuotaSnapshot>, now: &QuotaSnapshot) -> Option<String> {
    let newly_low: Vec<&QuotaWindow> = now
        .windows
        .iter()
        .filter(|w| w.is_low())
        .filter(|w| {
            // Already low last time we looked ⇒ not news.
            !previous
                .map(|p| {
                    p.windows
                        .iter()
                        .any(|old| old.label == w.label && old.is_low())
                })
                .unwrap_or(false)
        })
        .collect();
    if newly_low.is_empty() {
        return None;
    }
    let body = newly_low
        .iter()
        .map(|w| match w.reset_label() {
            Some(t) => format!("{} 剩 {:.0}%（{t} 重置）", w.label, w.remaining_percent),
            None => format!("{} 剩 {:.0}%", w.label, w.remaining_percent),
        })
        .collect::<Vec<_>>()
        .join("、");
    Some(format!("⚠️ 額度快用完了：{body}"))
}

/// Take the queued notice for `vendor`, if any. Delivering is the caller's
/// job; taking it here guarantees it is sent at most once.
pub fn take_pending_notice(vendor: &str) -> Option<String> {
    pending().write().ok()?.remove(vendor)
}

/// What we last heard from `vendor`, if anything.
pub fn latest(vendor: &str) -> Option<QuotaSnapshot> {
    cache().read().ok()?.get(vendor).cloned()
}

/// The newline-prefixed quota block for a vendor key, or `""` when we have
/// never heard from it. Prefer [`tag_lines_for_vendor`], which can tell
/// "this vendor has nothing to report" apart from "we failed to get it".
pub fn tag_lines_for(vendor: &str) -> String {
    latest(vendor).map(|s| s.tag_lines()).unwrap_or_default()
}

pub fn tag_lines_for_vendor(vendor: crate::bot::vendor::Vendor) -> String {
    use crate::bot::vendor::QuotaSource;
    match vendor.quota_source() {
        QuotaSource::NotApplicable(_) => "\n額度 —（廠商不提供）".to_string(),
        _ => match latest(vendor.key()) {
            Some(s) if !s.windows.is_empty() => s.tag_lines(),
            // Declared readable, nothing in the cache. Either the first turn
            // has not finished or the read is broken — either way he should
            // see that we tried and came back empty.
            _ => "\n⚠️ 額度 尚未取得".to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn claude_sample() -> serde_json::Value {
        json!({
            "status": "allowed",
            "resetsAt": 1893459600i64,
            "rateLimitType": "five_hour",
            "overageStatus": "rejected",
            "isUsingOverage": false,
            "unifiedWindows": {
                "five_hour": { "utilization": 0.10, "resetsAt": 1893459600i64 },
                "seven_day": { "utilization": 0.60, "resetsAt": 1893632400i64 }
            }
        })
    }

    #[test]
    fn claude_sample_payload_becomes_two_windows_shortest_first() {
        let s = from_claude(&claude_sample()).expect("sample payload must parse");
        assert_eq!(s.windows.len(), 2);
        assert_eq!(s.windows[0].label, "5h", "5 小時視窗要排前面");
        assert_eq!(s.windows[1].label, "週");
        assert!((s.windows[0].remaining_percent - 90.0).abs() < 0.01);
        assert!((s.windows[1].remaining_percent - 40.0).abs() < 0.01);
        assert_eq!(s.windows[1].resets_at, Some(1893632400));
    }

    #[test]
    fn claude_utilization_is_used_not_remaining() {
        // The whole point: 0.60 utilization is 40% LEFT, not 60%.
        let s = from_claude(&claude_sample()).unwrap();
        assert_eq!(s.tag_lines(), "\n5h 90% ↻09:00\n週 40% ↻01-03");
    }

    #[test]
    fn claude_without_unified_windows_yields_nothing() {
        let old = json!({ "status": "allowed", "rateLimitType": "five_hour",
                          "resetsAt": 1893459600i64 });
        assert_eq!(from_claude(&old), None);
    }

    fn codex_sample() -> serde_json::Value {
        json!({ "rateLimits": {
            "limitId": "codex",
            "primary": { "usedPercent": 35, "windowDurationMins": 10080,
                         "resetsAt": 1893805200i64 },
            "secondary": serde_json::Value::Null,
            "planType": "sample"
        }})
    }

    #[test]
    fn the_app_server_shape_parses_at_all() {
        let s = from_codex(&codex_sample()).expect("app-server 範例必須能解析");
        assert_eq!(s.windows.len(), 1, "codex 只有週視窗，secondary 是 null");
        assert_eq!(s.windows[0].label, "週", "標成「額度」就是欄位名又寫錯了");
        assert_eq!(s.tag_lines(), "\n週 65% ↻01-05");
    }

    #[test]
    fn both_spellings_are_accepted() {
        // app-server 走 camelCase、磁碟上的 rollout 檔走 snake_case，
        // kage 兩邊都會讀到。用其中一種去猜另一種，就是這次的錯。
        let snake = json!({ "rate_limits": { "primary": {
            "used_percent": 35.0, "window_minutes": 10080, "resets_at": 1893805200i64 } } });
        assert_eq!(
            from_codex(&snake).unwrap().tag_lines(),
            from_codex(&codex_sample()).unwrap().tag_lines(),
            "同一組數字，兩種拼法要render 出同一個結果"
        );
    }

    #[test]
    fn a_null_secondary_is_not_a_window() {
        let s = from_codex(&codex_sample()).unwrap();
        assert!(!s.tag_lines().contains("額度"), "null 不該變成一個沒名字的視窗");
    }

    #[test]
    fn codex_weekly_window_is_labelled_and_inverted() {
        let p = json!({ "rate_limits": { "primary": {
            "used_percent": 25.0, "window_minutes": 10080, "resets_at": 1893805200i64 } } });
        let s = from_codex(&p).expect("codex payload must parse");
        assert_eq!(s.tag_lines(), "\n週 75% ↻01-05");
        assert_eq!(s.windows[0].resets_at, Some(1893805200));
    }

    #[test]
    fn codex_two_windows_sort_shortest_first() {
        let p = json!({ "rate_limits": {
            "primary":   { "used_percent": 25.0, "window_minutes": 10080 },
            "secondary": { "used_percent": 40.0, "window_minutes": 300 } } });
        let s = from_codex(&p).unwrap();
        assert_eq!(s.tag_lines(), "\n5h 60%\n週 75%",
                   "先燒完的視窗要排前面，不能照 primary/secondary 的順序");
    }

    #[test]
    fn unknown_window_length_still_labels_itself() {
        assert_eq!(window_label(60), "1h");
        assert_eq!(window_label(2880), "2日");
        assert_eq!(window_label(90), "90分");
        assert_eq!(window_label(0), "額度");
    }

    #[test]
    fn a_vendor_that_reports_nothing_renders_the_old_tag() {
        assert_eq!(QuotaSnapshot::default().tag_lines(), "", "沒資料就不能多一個空行");
        assert_eq!(from_codex(&json!({})), None);
        assert_eq!(tag_lines_for("a-vendor-that-never-spoke"), "");
    }

    #[test]
    fn utilization_over_one_clamps_instead_of_going_negative() {
        let over = json!({ "unifiedWindows": { "five_hour": { "utilization": 1.4 } } });
        let s = from_claude(&over).unwrap();
        assert_eq!(s.windows[0].remaining_percent, 0.0, "不可以出現負數 %");
    }

    #[test]
    fn low_water_reports_the_window_closest_to_empty() {
        let s = QuotaSnapshot {
            windows: vec![
                QuotaWindow { label: "5h".into(), remaining_percent: 9.0, resets_at: None },
                QuotaWindow { label: "週".into(), remaining_percent: 3.0, resets_at: None },
            ],
        };
        assert_eq!(s.lowest_below_water().unwrap().label, "週");
        let healthy = from_claude(&claude_sample()).unwrap();
        assert!(healthy.lowest_below_water().is_none());
    }


    #[test]
    fn pipeline_puts_the_quota_into_the_tag_and_sends_it_standalone() {
        let src = include_str!("pipeline.rs");
        assert!(
            src.contains("quota::tag_lines_for"),
            "pipeline 沒把用量接進標籤，那這個功能對使用者等於不存在"
        );
        assert!(
            src.contains("pump.try_send_standalone(&build_tag_sent)"),
            "標籤必須獨立成一則訊息；在 agent 開始前送，不等冷卻"
        );
        assert!(
            src.contains("pump.edit_standalone(id, &fresh)"),
            "回合結束後必須回頭改那一則，否則數字永遠落後一輪"
        );
    }

    #[test]
    fn claude_stream_feeds_the_parser() {
        let src = include_str!("claude_stream.rs");
        assert!(
            src.contains("quota::from_claude(info)"),
            "claude 的 unifiedWindows 又被丟掉了"
        );
    }

    #[test]
    fn claude_dispatcher_records_what_it_parsed() {
        let src = include_str!("claude_cli_dispatcher.rs");
        assert!(
            src.contains("quota::record("),
            "解析完沒存起來，標籤讀不到任何東西"
        );
    }

    #[test]
    fn codex_app_server_stops_dropping_the_ratelimit_notification() {
        let src = include_str!("codex_app_server.rs");
        assert!(
            src.contains(r#"if method == "account/rateLimits/updated""#),
            "codex 的用量通知又掉回 unhandled notification 了"
        );
        assert!(
            src.contains("quota::from_codex(&params)"),
            "收到通知但沒解析等於沒收"
        );
    }

    #[test]
    fn router_asks_the_per_agent_dispatcher_not_the_fallback() {
        let src = include_str!("dispatcher_router.rs");
        let at = src
            .find("fn quota_vendor_for")
            .expect("router 必須轉發 quota_vendor_for");
        let body = &src[at..at + 200];
        assert!(
            body.contains("self.for_agent(agent)"),
            "一台 kage 同時跑 claude 和 codex，用 fallback 會讓每個 agent 都標成同一家：{body}"
        );
        assert!(
            !body.contains("self.fallback"),
            "不可以問 fallback：{body}"
        );
    }

    #[test]
    fn each_vendor_reports_its_own_cache_key() {
        // 「不同模型走不同路」的實際驗收：三種 dispatcher 各回各的。
        let claude = include_str!("claude_cli_dispatcher.rs");
        assert!(claude.contains("Vendor::Claude"), "claude dispatcher 要回 Vendor::Claude");
        let codex_cli = include_str!("codex_cli_dispatcher.rs");
        assert!(codex_cli.contains("Vendor::Codex"), "codex CLI 要回 Vendor::Codex");
        let codex_app = include_str!("codex_app_server.rs");
        assert!(codex_app.contains("Vendor::Codex"), "codex app-server 要回 Vendor::Codex");
        // 不回報用量的 vendor 保持沉默：trait 的預設就是 None。
        let gemini = include_str!("gemini_cli_dispatcher.rs");
        assert!(
            !gemini.contains("fn quota_vendor_for"),
            "gemini 不該自己實作，走 trait 預設的 None，標籤就會跟今天一模一樣"
        );

    }

    fn win(label: &str, pct: f32) -> QuotaWindow {
        QuotaWindow { label: label.into(), remaining_percent: pct, resets_at: None }
    }

    #[test]
    fn the_windows_stay_in_one_message_one_line_each() {
        let s = from_claude(&claude_sample()).unwrap();
        let block = s.tag_lines();
        assert!(!block.contains("KAGE_SPLIT"), "不可以拆成多則通知：{block}");
        assert!(!block.contains(" · "), "已經改成換行，不該再有點分隔：{block}");
        assert_eq!(block.matches('\n').count(), 2, "兩個視窗兩行：{block:?}");
        assert!(block.starts_with('\n'), "要自帶開頭換行，呼叫端直接串接");
        assert!(!block.ends_with('\n'), "結尾不留空行");
    }

    #[test]
    fn reset_is_trimmed_to_what_the_window_needs() {
        // 5 小時視窗一定在今明兩天內重置 ⇒ 只要時鐘；週視窗要日期，時鐘是雜訊。
        let five_h = QuotaWindow { label: "5h".into(), remaining_percent: 50.0,
                                   resets_at: Some(1893459600) };
        assert_eq!(five_h.reset_label().as_deref(), Some("09:00"));
        let weekly = QuotaWindow { label: "週".into(), remaining_percent: 50.0,
                                   resets_at: Some(1893632400) };
        assert_eq!(weekly.reset_label().as_deref(), Some("01-03"));
        // 廠商沒給就不顯示，不要自己算一個。
        assert_eq!(win("週", 50.0).reset_label(), None);
        assert_eq!(win("週", 50.0).render(), "週 50%");
    }

    #[test]
    fn a_low_window_shows_both_the_warning_and_when_it_comes_back() {
        let w = QuotaWindow { label: "週".into(), remaining_percent: 6.0,
                              resets_at: Some(1893632400) };
        assert_eq!(w.render(), "⚠️ 週 6% ↻01-03");
    }

    #[test]
    fn the_line_is_twenty_percent() {
        assert_eq!(LOW_WATER_PERCENT, 20.0, "Default threshold is 20%");
        assert!(win("週", 19.9).is_low());
        assert!(!win("週", 20.0).is_low(), "剛好 20% 不算低");
    }

    #[test]
    fn a_low_window_is_marked_in_the_tag() {
        let s = QuotaSnapshot { windows: vec![win("5h", 12.0), win("週", 55.0)] };
        assert_eq!(s.tag_lines(), "\n⚠️ 5h 12%\n週 55%");
    }

    #[test]
    fn the_notice_fires_on_the_crossing_and_not_again() {
        let healthy = QuotaSnapshot { windows: vec![win("週", 45.0)] };
        let low = QuotaSnapshot { windows: vec![win("週", 18.0)] };
        let lower = QuotaSnapshot { windows: vec![win("週", 4.0)] };

        assert_eq!(crossing(Some(&healthy), &healthy), None, "沒過線就不吵");
        let first = crossing(Some(&healthy), &low).expect("第一次跌破要通知");
        assert!(first.contains("週 剩 18%"), "{first}");
        assert_eq!(
            crossing(Some(&low), &lower),
            None,
            "已經在線下就不再重複 —— 他最忙的時候正好是額度最低的時候"
        );
    }

    #[test]
    fn a_window_that_reset_can_warn_again_next_time() {
        let low = QuotaSnapshot { windows: vec![win("5h", 8.0)] };
        let reset = QuotaSnapshot { windows: vec![win("5h", 100.0)] };
        assert_eq!(crossing(Some(&low), &reset), None);
        assert!(
            crossing(Some(&reset), &low).is_some(),
            "重置完再跌破，要重新通知一次"
        );
    }

    #[test]
    fn first_ever_sighting_below_the_line_still_warns() {
        let low = QuotaSnapshot { windows: vec![win("週", 5.0)] };
        assert!(
            crossing(None, &low).is_some(),
            "重啟後第一次就看到低於水位，也要講"
        );
    }

    #[test]
    fn a_notice_is_delivered_at_most_once() {
        record("notice-test", QuotaSnapshot { windows: vec![win("週", 50.0)] });
        assert_eq!(take_pending_notice("notice-test"), None);
        record("notice-test", QuotaSnapshot { windows: vec![win("週", 7.0)] });
        assert!(take_pending_notice("notice-test").is_some(), "第一次要拿得到");
        assert_eq!(take_pending_notice("notice-test"), None, "第二次必須是空的");
    }

    #[test]
    fn pipeline_actually_delivers_the_notice() {
        let src = include_str!("pipeline.rs");
        assert!(
            src.contains("quota::take_pending_notice(vendor.key())"),
            "警告算出來了但沒人送，等於沒有這個功能"
        );
        // 拿走就只有這一次：要用會等冷卻、遇 429 重送的那個送法，
        // 不能用標籤那個「只試一次」的。只看程式行（去掉測試區和註解）。
        let production = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let code: String = production
            .lines()
            .map(|line| line.split("//").next().unwrap_or(""))
            .collect::<String>()
            .split_whitespace()
            .collect();
        let taken = ["take_pending_", "notice(vendor.key())"].concat();
        let at = code.find(&taken).expect("拿警告的那一行");
        let block: String = code[at..].chars().take(160).collect();
        let waits = ["pump.send_", "standalone(&notice)"].concat();
        assert!(
            block.contains(&waits),
            "拿走的警告要馬上用會等冷卻的 send_standalone 送出：{block}"
        );
    }

    #[test]
    fn a_vendor_with_no_quota_says_so_instead_of_staying_silent() {
        use crate::bot::vendor::Vendor;
        // gemini 宣告 NotApplicable ⇒ 講明「廠商不提供」，不是留白。
        let g = tag_lines_for_vendor(Vendor::Gemini);
        assert!(g.contains("廠商不提供"), "{g}");
        assert!(!g.is_empty(), "留白會讓『不提供』跟『壞掉』長得一樣");
    }

    #[test]
    fn a_vendor_that_should_report_but_has_not_is_flagged() {
        use crate::bot::vendor::Vendor;
        let c = tag_lines_for_vendor(Vendor::Claude);
        assert!(c.contains("尚未取得"), "{c}");
        assert!(c.contains('⚠'), "應該有卻沒有，要看得出來是異常：{c}");
    }

    #[test]
    fn a_vendor_with_real_numbers_shows_them_not_the_placeholder() {
        use crate::bot::vendor::Vendor;
        record(Vendor::Codex.key(), from_codex(&codex_sample()).unwrap());
        let out = tag_lines_for_vendor(Vendor::Codex);
        assert_eq!(out, "\n週 65% ↻01-05");
        assert!(!out.contains("尚未取得"));
        assert!(!out.contains("廠商不提供"));
    }

    #[test]
    fn cache_round_trips_per_vendor() {
        record("claude-test", from_claude(&claude_sample()).unwrap());
        assert_eq!(tag_lines_for("claude-test"), "\n5h 90% ↻09:00\n週 40% ↻01-03");
        assert_eq!(tag_lines_for("codex-test"), "");
    }
}
