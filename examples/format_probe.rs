//! Live-acceptance probe for the outbound markdown renderer (#263).
//!
//! Prints the exact JSON `text`/`parse_mode` fields kage would send, via the
//! same [`kage::bot::outbound::api_text_fields`] the raw-HTTP senders use —
//! so what a human pipes to `curl` is byte-for-byte what production ships.
//! No token handling here; the caller owns transport and secrets.
//!
//! Usage: cargo run --example format_probe -- [good|bad]
//!   good → a full-format demo message (bold / code / heading / table)
//!   bad  → deliberately broken HTML, bypassing finalize, to confirm the
//!          entity-rejection error string our fallback net matches on.

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "good".into());
    match mode.as_str() {
        "good" => {
            let demo = "🧪 **渲染層真實驗收**（branch build 直送 TG API）\n\
                        \n\
                        ## 這行原本是 md 標題\n\
                        粗體：**有效**｜等寬：`cargo test`｜連結：[kage #263](https://github.com/example-org/kage/pull/263)\n\
                        角括號原樣顯示：if x < 3 && y > 1\n\
                        \n\
                        下面原本是一個 markdown 表格：\n\
                        | 項目 | 狀態 | 備註 |\n\
                        |---|---|---|\n\
                        | 出口渲染 | **完成** | 1508 綠 |\n\
                        | 降級網 | 完成 | TG 拒收字串已實測 |\n\
                        \n\
                        ```\n\
                        code block 內 **不會** 變粗體\n\
                        ```";
            println!("{}", kage::bot::outbound::api_text_fields(demo));
        }
        "bad" => {
            // Hand-built payload with unbalanced HTML — what a renderer bug
            // would look like IF the html_balanced gate did not exist. Sent
            // raw (no finalize) to confirm TG answers with the exact
            // "can't parse entities" string tg_sender's net matches on.
            println!(
                "{}",
                serde_json::json!({ "text": "<b>未閉合的粗體", "parse_mode": "HTML" })
            );
        }
        other => {
            eprintln!("unknown mode: {other} (use good|bad)");
            std::process::exit(2);
        }
    }
}
