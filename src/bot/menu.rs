
use serde::Deserialize;
use std::path::Path;

/// File name looked up at the agent repo root.
pub const MENU_FILE: &str = "menu.yaml";
/// Hard cap on menu items — one button per row; more than this stops
/// being a "quick menu" and starts being a scrolling wall.
pub const MAX_ITEMS: usize = 20;
pub const EXPIRY_SECS: i64 = 300;
/// Reserved key carried by the always-appended cancel button.
pub const CANCEL_KEY: &str = "__cancel";
/// Longest user-defined key accepted. Keeps worst-case callback_data
/// (`menu:` + 19-digit uid + `:` + key) under Telegram's 64-byte cap.
pub const MAX_KEY_LEN: usize = 32;

/// Raw deserialization target for `menu.yaml`. Strict
/// (`deny_unknown_fields`) so an agent typo like `promt:` fails loudly
/// instead of silently rendering a broken button.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMenuFile {
    #[serde(default)]
    title: Option<String>,
    items: Vec<RawItem>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawItem {
    key: String,
    label: String,
    action: String,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

/// What a validated button does on click.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuAction {
    /// Dispatch this instruction text to the topic's agent as the
    /// clicking user (wakes the LLM; boundary checks apply).
    Prompt(String),
    /// Post this canned text into the thread. LLM stays asleep.
    Text(String),
}

/// One validated menu entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    pub key: String,
    pub label: String,
    pub action: MenuAction,
}

/// A validated, renderable menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Menu {
    pub title: String,
    pub items: Vec<MenuItem>,
}

/// `/menu` (optionally `/menu@BotName`) as the whole message.
pub fn parse_menu_command(text: &str) -> bool {
    let trimmed = text.trim();
    let head = trimmed.split('@').next().unwrap_or(trimmed);
    head.eq_ignore_ascii_case(crate::bot::commands::CommandId::Menu.keyword())
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_KEY_LEN
        && !key.starts_with("__")
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Parse + validate the YAML text of a menu file. `agent_name` is used
/// for the default title and for error messages agents can act on.
pub fn parse_menu_file(raw: &str, agent_name: &str) -> Result<Menu, String> {
    let parsed: RawMenuFile = serde_yaml::from_str(raw)
        .map_err(|e| format!("YAML 解析失敗：{e}"))?;
    if parsed.items.is_empty() {
        return Err("items 是空的——選單至少要有一顆按鈕".into());
    }
    if parsed.items.len() > MAX_ITEMS {
        return Err(format!(
            "items 有 {} 項，超過上限 {MAX_ITEMS}——快捷選單塞不下這麼多，請拆子選單指令",
            parsed.items.len()
        ));
    }
    let mut seen: Vec<&str> = Vec::with_capacity(parsed.items.len());
    let mut items = Vec::with_capacity(parsed.items.len());
    for (i, item) in parsed.items.iter().enumerate() {
        let pos = i + 1;
        if !valid_key(&item.key) {
            return Err(format!(
                "第 {pos} 項 key「{}」不合法：限小寫英數/_/-、長度 ≤ {MAX_KEY_LEN}、不得以 __ 開頭（保留字）",
                item.key
            ));
        }
        if seen.contains(&item.key.as_str()) {
            return Err(format!("key「{}」重複——每顆按鈕要有唯一 key", item.key));
        }
        seen.push(&item.key);
        if item.label.trim().is_empty() {
            return Err(format!("第 {pos} 項（key={}）label 是空的", item.key));
        }
        if item.label.chars().count() > 60 {
            return Err(format!(
                "第 {pos} 項（key={}）label 超過 60 字，TG 按鈕會截斷",
                item.key
            ));
        }
        let action = match item.action.as_str() {
            "prompt" => match (&item.prompt, &item.text) {
                (Some(p), None) if !p.trim().is_empty() => MenuAction::Prompt(p.clone()),
                (Some(_), None) => {
                    return Err(format!("第 {pos} 項（key={}）prompt 是空的", item.key))
                }
                (None, _) => {
                    return Err(format!(
                        "第 {pos} 項（key={}）action=prompt 但缺 prompt 欄位",
                        item.key
                    ))
                }
                (Some(_), Some(_)) => {
                    return Err(format!(
                        "第 {pos} 項（key={}）action=prompt 不應同時有 text 欄位",
                        item.key
                    ))
                }
            },
            "text" => match (&item.text, &item.prompt) {
                (Some(t), None) if !t.trim().is_empty() => MenuAction::Text(t.clone()),
                (Some(_), None) => {
                    return Err(format!("第 {pos} 項（key={}）text 是空的", item.key))
                }
                (None, _) => {
                    return Err(format!(
                        "第 {pos} 項（key={}）action=text 但缺 text 欄位",
                        item.key
                    ))
                }
                (Some(_), Some(_)) => {
                    return Err(format!(
                        "第 {pos} 項（key={}）action=text 不應同時有 prompt 欄位",
                        item.key
                    ))
                }
            },
            other => {
                return Err(format!(
                    "第 {pos} 項（key={}）action「{other}」不認得——只支援 prompt（喚醒 agent）或 text（固定文字，零 LLM）",
                    item.key
                ))
            }
        };
        items.push(MenuItem {
            key: item.key.clone(),
            label: item.label.trim().to_string(),
            action,
        });
    }
    let title = parsed
        .title
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| format!("{agent_name} 選單"));
    Ok(Menu { title, items })
}

/// Read `menu.yaml` from an agent repo. `Ok(None)` = file absent (the
/// agent simply has no menu). `Err` = file exists but is unreadable or
/// invalid — surfaced verbatim so whoever maintains it can fix it.
pub fn load_menu(repo_path: &Path, agent_name: &str) -> Result<Option<Menu>, String> {
    let path = repo_path.join(MENU_FILE);
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| format!("讀取 {MENU_FILE} 失敗：{e}"))?;
    parse_menu_file(&raw, agent_name).map(Some)
}

/// Parsed `menu:` callback. Wire format: `menu:<invoker_uid>:<key>`.
/// The invoker uid rides in the payload so the click gate needs no
/// server-side state and survives restarts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuCallback {
    pub invoker: i64,
    pub key: String,
}

impl MenuCallback {
    pub fn to_data(&self) -> String {
        format!("menu:{}:{}", self.invoker, self.key)
    }

    /// Returns `None` for non-menu payloads so the callback dispatcher
    /// falls through to other handlers.
    pub fn from_data(data: &str) -> Option<Self> {
        let rest = data.strip_prefix("menu:")?;
        let (uid, key) = rest.split_once(':')?;
        let invoker: i64 = uid.parse().ok()?;
        if key.is_empty() {
            return None;
        }
        Some(Self {
            invoker,
            key: key.to_string(),
        })
    }
}

/// Render a validated menu into `(label, callback_data)` rows — one
/// button per row (CJK labels truncate on narrow phones otherwise; same
/// choice as the /effort agent picker), with the ✖ 取消 row appended.
pub fn build_rows(menu: &Menu, invoker: i64) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = menu
        .items
        .iter()
        .map(|item| {
            (
                item.label.clone(),
                MenuCallback {
                    invoker,
                    key: item.key.clone(),
                }
                .to_data(),
            )
        })
        .collect();
    rows.push((
        "✖ 取消".to_string(),
        MenuCallback {
            invoker,
            key: CANCEL_KEY.to_string(),
        }
        .to_data(),
    ));
    rows
}

/// Click-time expiry check against the menu message's own TG send
/// timestamp. Stateless — works across kage restarts, unlike the
/// best-effort visual timer.
pub fn is_expired(sent_at_unix: i64, now_unix: i64) -> bool {
    now_unix - sent_at_unix > EXPIRY_SECS
}

pub fn find_item<'a>(menu: &'a Menu, key: &str) -> Option<&'a MenuItem> {
    menu.items.iter().find(|i| i.key == key)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = r#"
title: 創作選單
items:
  - key: new_article
    label: 📝 新文章
    action: prompt
    prompt: 開始新文章流程：先列出主題清單讓我選
  - key: status
    label: 📊 流水線狀態
    action: text
    text: "草稿 1 篇；下一步：選封面"
"#;

    // ── command matcher ────────────────────────────────────────────

    #[test]
    fn command_matches_bare_and_bot_suffix() {
        assert!(parse_menu_command("/menu"));
        assert!(parse_menu_command("  /menu  "));
        assert!(parse_menu_command("/MENU"));
        assert!(parse_menu_command("/menu@kage_bot"));
    }

    #[test]
    fn command_rejects_lookalikes() {
        assert!(!parse_menu_command("menu"));
        assert!(!parse_menu_command("/menus"));
        assert!(!parse_menu_command("/menu extra"));
        assert!(!parse_menu_command("打 /menu 看看"));
    }

    // ── schema / validation ────────────────────────────────────────

    #[test]
    fn valid_file_parses_both_action_kinds() {
        let menu = parse_menu_file(VALID, "故事編輯室").unwrap();
        assert_eq!(menu.title, "創作選單");
        assert_eq!(menu.items.len(), 2);
        assert_eq!(
            menu.items[0].action,
            MenuAction::Prompt("開始新文章流程：先列出主題清單讓我選".into())
        );
        assert!(matches!(menu.items[1].action, MenuAction::Text(_)));
    }

    #[test]
    fn missing_title_defaults_to_agent_name() {
        let raw = "items:\n  - key: a\n    label: A\n    action: text\n    text: hi\n";
        let menu = parse_menu_file(raw, "財務").unwrap();
        assert_eq!(menu.title, "財務 選單");
    }

    #[test]
    fn action_prompt_without_prompt_field_fails() {
        let raw = "items:\n  - key: a\n    label: A\n    action: prompt\n";
        let err = parse_menu_file(raw, "x").unwrap_err();
        assert!(err.contains("缺 prompt"), "err was: {err}");
    }

    #[test]
    fn action_text_with_prompt_field_fails() {
        let raw = "items:\n  - key: a\n    label: A\n    action: text\n    text: t\n    prompt: p\n";
        let err = parse_menu_file(raw, "x").unwrap_err();
        assert!(err.contains("不應同時有"), "err was: {err}");
    }

    #[test]
    fn unknown_action_fails_loud() {
        let raw = "items:\n  - key: a\n    label: A\n    action: shell\n    text: rm -rf\n";
        let err = parse_menu_file(raw, "x").unwrap_err();
        assert!(err.contains("不認得"), "err was: {err}");
    }

    #[test]
    fn unknown_yaml_field_fails_loud() {
        // typo'd field name must not silently vanish
        let raw = "items:\n  - key: a\n    label: A\n    action: prompt\n    promt: 打錯字\n";
        assert!(parse_menu_file(raw, "x").is_err());
    }

    #[test]
    fn duplicate_keys_fail() {
        let raw = "items:\n  - key: a\n    label: A\n    action: text\n    text: t\n  - key: a\n    label: B\n    action: text\n    text: t\n";
        let err = parse_menu_file(raw, "x").unwrap_err();
        assert!(err.contains("重複"), "err was: {err}");
    }

    #[test]
    fn reserved_and_malformed_keys_fail() {
        for bad in ["__cancel", "__x", "A", "中文", "has space", "", "x".repeat(33).as_str()] {
            let raw = format!(
                "items:\n  - key: \"{bad}\"\n    label: A\n    action: text\n    text: t\n"
            );
            assert!(
                parse_menu_file(&raw, "x").is_err(),
                "key {bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn empty_and_oversized_item_lists_fail() {
        assert!(parse_menu_file("items: []\n", "x").is_err());
        let mut raw = String::from("items:\n");
        for i in 0..21 {
            raw.push_str(&format!(
                "  - key: k{i}\n    label: L{i}\n    action: text\n    text: t\n"
            ));
        }
        let err = parse_menu_file(&raw, "x").unwrap_err();
        assert!(err.contains("上限"), "err was: {err}");
    }

    // ── callback codec ─────────────────────────────────────────────

    #[test]
    fn callback_round_trips() {
        let cb = MenuCallback { invoker: 123456789, key: "new_article".into() };
        assert_eq!(MenuCallback::from_data(&cb.to_data()), Some(cb));
    }

    #[test]
    fn callback_worst_case_fits_telegram_64_byte_cap() {
        let cb = MenuCallback { invoker: i64::MAX, key: "x".repeat(MAX_KEY_LEN) };
        assert!(
            cb.to_data().len() <= 64,
            "worst case callback_data is {} bytes",
            cb.to_data().len()
        );
    }

    #[test]
    fn callback_rejects_foreign_payloads() {
        assert!(MenuCallback::from_data("xfer:000000001").is_none());
        assert!(MenuCallback::from_data("menu:notanum:key").is_none());
        assert!(MenuCallback::from_data("menu:42:").is_none());
        assert!(MenuCallback::from_data("menu:42").is_none());
        assert!(MenuCallback::from_data("").is_none());
    }

    // ── rows / expiry / lookup ─────────────────────────────────────

    #[test]
    fn rows_are_ordered_and_end_with_cancel_bound_to_invoker() {
        let menu = parse_menu_file(VALID, "x").unwrap();
        let rows = build_rows(&menu, 42);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].0, "📝 新文章");
        assert_eq!(rows[0].1, "menu:42:new_article");
        assert_eq!(rows[2].0, "✖ 取消");
        assert_eq!(rows[2].1, format!("menu:42:{CANCEL_KEY}"));
    }

    #[test]
    fn expiry_boundary_is_five_minutes() {
        let t0 = 1_700_000_000;
        assert!(!is_expired(t0, t0 + 299));
        assert!(!is_expired(t0, t0 + 300));
        assert!(is_expired(t0, t0 + 301));
    }

    #[test]
    fn find_item_hits_and_misses() {
        let menu = parse_menu_file(VALID, "x").unwrap();
        assert!(find_item(&menu, "status").is_some());
        assert!(find_item(&menu, "gone").is_none());
    }

    #[test]
    fn load_menu_absent_file_is_none_not_error() {
        let dir = std::env::temp_dir().join("kage-menu-test-absent");
        let _ = std::fs::create_dir_all(&dir);
        assert_eq!(load_menu(&dir, "x").unwrap(), None);
    }


    #[test]
    fn command_is_registered_in_both_tg_menus() {
        let src = include_str!("../main.rs");
        assert!(
            src.contains("commands::owner_menu()") && src.contains("commands::member_menu()"),
            "main.rs must build both TG menus from the command table"
        );
        let name = crate::bot::commands::CommandId::Menu.name();
        assert!(crate::bot::commands::owner_menu().iter().any(|(n, _)| *n == name), "/menu must be in both menus");
        assert!(crate::bot::commands::member_menu().iter().any(|(n, _)| *n == name), "/menu must be in both menus");
    }

    /// 訊息路徑要真的呼叫 parse_menu_command——不然指令永遠進 LLM。
    #[test]
    fn message_path_calls_the_parser() {
        let src = include_str!("teloxide_runner.rs");
        assert!(
            src.contains("parse_menu_command(&text)"),
            "teloxide_runner 訊息路徑沒接 /menu"
        );
    }

    #[test]
    fn callback_path_dispatches_menu_before_owner_gate() {
        let src = include_str!("teloxide_runner.rs");
        let menu_pos = src
            .find("MenuCallback::from_data")
            .expect("callback 路徑沒接 MenuCallback");
        let gate_pos = src
            .find(r#"if data == "dep_force""#)
            .expect("owner-gate 標記不見了——這條守衛要跟著改");
        assert!(
            menu_pos < gate_pos,
            "menu callback 必須在 owner-gate 之前處理"
        );
    }

    #[test]
    fn click_handler_keeps_the_invoker_gate() {
        let src = include_str!("teloxide_runner.rs");
        assert!(
            src.contains("clicker != mc.invoker"),
            "handle_menu_click 的 invoker gate 不見了"
        );
    }

    /// 取消鍵要用共用常數處理，且真的接在 click handler 裡。
    #[test]
    fn click_handler_handles_the_cancel_key() {
        let src = include_str!("teloxide_runner.rs");
        assert!(
            src.contains("menu::CANCEL_KEY"),
            "handle_menu_click 沒有處理 ✖ 取消（CANCEL_KEY）"
        );
    }

    /// 逾時計時器要用同一個常數——防止「檔案裡 300、runner 裡手打 600」
    /// 兩邊漂移。
    #[test]
    fn expiry_timer_uses_the_shared_constant() {
        let src = include_str!("teloxide_runner.rs");
        assert!(
            src.contains("menu::EXPIRY_SECS"),
            "runner 的計時器沒用 menu::EXPIRY_SECS"
        );
    }
}
