
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::bot::dispatcher::DispatchError;
use crate::bot::pipeline::PipelineError;

/// Fixed text of the log line for an unexplained failure, so it can be found
/// with one `journalctl | grep` regardless of what the error said.
pub const UNEXPLAINED_MARKER: &str = "UNEXPLAINED_FAILURE";

const RAW_SHOWN_MAX_CHARS: usize = 600;

/// Where unexplained failures are written down. `None` until
/// [`install_global`] runs, so unit tests never touch a real data dir.
static LEDGER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// `<data_dir>/failures/unexplained.jsonl`.
pub fn ledger_path(data_dir: &Path) -> PathBuf {
    data_dir.join("failures").join("unexplained.jsonl")
}

/// Point the process-wide ledger at `data_dir`. Idempotent.
pub fn install_global(data_dir: &Path) {
    let _ = LEDGER.set(ledger_path(data_dir));
}

/// What a person reads when a turn fails. Unexplained failures are recorded
/// in the installed ledger as a side effect.
pub fn describe(err: &PipelineError) -> String {
    describe_with(err, LEDGER.get().map(PathBuf::as_path))
}

/// [`describe`] with the ledger spelled out, so tests can point it at a
/// temp dir (or at nothing).
pub fn describe_with(err: &PipelineError, ledger: Option<&Path>) -> String {
    let explained = match err {
        PipelineError::Dispatch(dispatch) => explain(dispatch),
        // Routing and audit failures have no entry yet — when one happens it
        // lands in the ledger like any other.
        PipelineError::Route(_) | PipelineError::Audit(_) => None,
    };
    if let Some(text) = explained {
        return text;
    }
    let raw = err.to_string();
    let agent = match err {
        PipelineError::Dispatch(dispatch) => agent_of(dispatch),
        PipelineError::Route(_) | PipelineError::Audit(_) => None,
    };
    let recorded = note_unexplained(ledger, agent, &raw);
    unexplained_text(&raw, recorded)
}

/// The list. `None` means "no plain-language entry yet".
pub fn explain(err: &DispatchError) -> Option<String> {
    use crate::bot::claude_cli_dispatcher::{AUTH_EXPIRED_HINT, STALE_RESUME_MSG_PREFIX};
    use crate::bot::codex_app_server::{PRIOR_STOP_UNCONFIRMED_MSG, REVIEW_STOPPED_PREFIX};
    // No wildcard arm and no `..` on the variant list: a new kind of failure
    // has to be given words (or an explicit `None`) before kage builds.
    match err {
        DispatchError::RateLimited { agent, vendor, raw, retry_at } => {
            Some(rate_limited_text(agent, vendor, raw, *retry_at))
        }
        DispatchError::UpstreamBusy { agent, vendor, category, attempts, status } => {
            Some(upstream_busy_text(agent, vendor, category, *attempts, *status))
        }
        DispatchError::NoOutput { agent, vendor } => {
            let who = match vendor {
                Some(vendor) => format!("{agent}（{vendor}）"),
                None => agent.clone(),
            };
            Some(with_raw(
                format!(
                    "🤷 {who} 這一輪沒有產生任何內容，kage 也沒有收到錯誤訊息。\n\n\
                     這不是你的問題。再問一次通常就好；如果連續發生，代表有還沒查到的原因，\
                     值得去看 log。"
                ),
                err,
            ))
        }
        DispatchError::Timeout(agent) => Some(with_raw(
            format!(
                "⏱ {agent} 這一輪跑超過時限，kage 已經結束它，答案沒有寫完。\n\n\
                 已經做完的操作不會自動復原。可以再問一次，或把問題拆小一點。"
            ),
            err,
        )),
        // Already written for a person, in his language, by kage itself.
        DispatchError::Cancelled(_) => Some(format!("⏹ {err}")),
        DispatchError::StopUnconfirmed { .. } => Some(format!("⚠️ {err}")),
        DispatchError::Backend { agent, message } => {
            if message == AUTH_EXPIRED_HINT {
                // The hint is the whole instruction; it deliberately does not
                // repeat the raw text.
                Some(message.clone())
            } else if message.starts_with(STALE_RESUME_MSG_PREFIX) {
                Some(with_raw(
                    format!(
                        "🔁 {agent} 接不回先前的 Claude 對話——那段對話在 Claude 那邊已經不存在了。\n\n\
                         kage 已經清掉舊的對話代號，再問一次就會從新的對話開始；\
                         先前聊過的內容由記憶檔接回來。"
                    ),
                    err,
                ))
            } else if message == PRIOR_STOP_UNCONFIRMED_MSG {
                Some(format!(
                    "⚠️ {agent} 的上一輪被要求停止，但執行端沒有確認真的停了，\
                     所以 kage 不讓新的一輪開始，以免兩輪同時動到同一份東西。\n\n\
                     {message}"
                ))
            } else if message.starts_with(REVIEW_STOPPED_PREFIX) {
                // Says what to do itself: other places show it without this list.
                Some(format!("🛑 {message}\n\n已經做完的操作不會自動復原。"))
            } else {
                None
            }
        }
    }
}

fn rate_limited_text(
    agent: &str,
    vendor: &str,
    raw: &str,
    retry_at: Option<chrono::DateTime<chrono::Utc>>,
) -> String {
    use crate::bot::vendor::{UsageLimitSignal, Vendor};
    let resets = retry_at
        .and_then(|t| crate::bot::usage_limit::taipei_time(t.timestamp()))
        .map(|t| format!("重設時間：{t}（台北時間）\n"))
        .unwrap_or_default();
    let page = Vendor::ALL
        .iter()
        .find(|v| v.key() == vendor)
        .and_then(|v| match v.usage_limit_signal() {
            UsageLimitSignal::TurnStream { settings_page } => Some(settings_page),
            UsageLimitSignal::NotApplicable(_) => None,
        })
        .map(|url| format!("\n• 到 {url} 看額度；那裡如果有「重設」可以按，按完再問一次。"))
        .unwrap_or_default();
    format!(
        "🚧 {agent} 用完了 {vendor} 的額度，這一輪沒有跑完。\n\n\
         {resets}廠商說明：{raw}\n\n\
         這是額度上限，不是壞掉。現在重問只會再撞一次；\
         其他跑在別家模型的 agent 不受影響。\n\n\
         想現在就繼續：\n\
         • 打 /model，按按鈕把 {agent} 換成另一個模型。如果用完的是整個帳號共用的額度，要換別家的模型。{page}"
    )
}

fn upstream_busy_text(
    agent: &str,
    vendor: &str,
    category: &str,
    attempts: u32,
    status: Option<u64>,
) -> String {
    let code = match status {
        Some(s) => format!("（{category} / HTTP {s}）"),
        None => format!("（{category}）"),
    };
    let (headline, explanation, advice) = match category {
        "overloaded" => (
            format!("{vendor} 現在過載"),
            "**這是廠商服務端暫時過載，不是你的問題，也不是 kage 壞掉。**"
                .to_string(),
            "通常幾十分鐘內會恢復，過一陣子再問一次就好".to_string(),
        ),
        "rate_limit" => (
            format!("{vendor} 拒絕了目前的請求頻率"),
            "**這次是請求頻率或帳號配額限制，不代表廠商過載，也不是 agent 失憶。**"
                .to_string(),
            "先等幾分鐘再送一次；若持續發生，再查帳號配額與 kage 的送出頻率"
                .to_string(),
        ),
        "server_error" => (
            format!("{vendor} 回傳伺服器錯誤"),
            "**這是廠商服務端錯誤，不是你的問題，也不是 kage 壞掉。**"
                .to_string(),
            "這類錯誤通常是暫時的，稍後再問一次即可".to_string(),
        ),
        other => (
            format!("{vendor} 暫時無法處理請求（{other}）"),
            "**這一輪沒有成功送到模型；目前不能把原因一概說成過載。**"
                .to_string(),
            "稍後再問一次；若持續發生，再檢查廠商狀態".to_string(),
        ),
    };
    format!(
        "⏳ {headline}，{agent} 這一輪沒跑起來。\n\n\
         已經自動重試 {attempts} 次，每次都被擋回來 {code}。\n\n\
         {explanation} {advice}；跑在別家模型的 agent 不受影響。"
    )
}

/// Plain words first, the original underneath: if the plain words are wrong,
/// the truth is still on screen.
fn with_raw(plain: String, err: &DispatchError) -> String {
    format!("{plain}\n\n（原始訊息：{err}）")
}

fn unexplained_text(raw: &str, recorded: bool) -> String {
    let shown: String = raw.chars().take(RAW_SHOWN_MAX_CHARS).collect();
    let cut = if raw.chars().count() > RAW_SHOWN_MAX_CHARS {
        "…（太長，其餘在 log 裡）"
    } else {
        ""
    };
    // Only claim what happened: "written down" is said when the line is on
    // disk, not when writing it was merely attempted.
    let ledger = if recorded {
        "kage 已經把它記進「未整理錯誤」清單，之後補上。"
    } else {
        "這次沒能記進「未整理錯誤」清單，只留在 log 裡。"
    };
    format!(
        "✗ 這一輪沒有完成。\n\n\
         這種錯誤還沒有白話說明，{ledger}原始訊息：\n\
         {shown}{cut}"
    )
}

fn agent_of(err: &DispatchError) -> Option<&str> {
    match err {
        DispatchError::Backend { agent, .. }
        | DispatchError::StopUnconfirmed { agent, .. }
        | DispatchError::UpstreamBusy { agent, .. }
        | DispatchError::RateLimited { agent, .. }
        | DispatchError::NoOutput { agent, .. } => Some(agent),
        DispatchError::Timeout(agent) | DispatchError::Cancelled(agent) => Some(agent),
    }
}

/// Log the fixed marker and, when a ledger is installed, append one line.
/// Returns whether the line is on disk. Never fails the caller: the person is
/// about to be told about a failure already, and a full disk must not turn
/// that into silence.
fn note_unexplained(ledger: Option<&Path>, agent: Option<&str>, raw: &str) -> bool {
    tracing::warn!(
        target: "kage::failure_text",
        agent = agent.unwrap_or("-"),
        raw = %raw,
        "{UNEXPLAINED_MARKER}: a failure with no plain-language entry was shown verbatim"
    );
    let Some(path) = ledger else { return false };
    match append_ledger_line(path, agent, raw, chrono::Utc::now()) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(
                target: "kage::failure_text",
                path = %path.display(),
                error = %error,
                "could not write the unexplained-failure ledger"
            );
            false
        }
    }
}

fn append_ledger_line(
    path: &Path,
    agent: Option<&str>,
    raw: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // The whole record, newline included, in ONE write under a process-wide
    // lock: turns in different chats fail on different workers, and a record
    // formatted piece by piece into an append-mode file can interleave with
    // another into a line that no longer parses.
    let mut line = serde_json::json!({
        "ts": now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "agent": agent,
        "raw": raw,
    })
    .to_string();
    line.push('\n');
    static WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one_at_a_time = WRITE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dispatch(err: DispatchError) -> PipelineError {
        PipelineError::Dispatch(err)
    }

    fn unknown_backend() -> PipelineError {
        dispatch(DispatchError::Backend {
            agent: "旅遊".into(),
            message: "ActiveTurnNotSteerable(Compact)".into(),
        })
    }

    fn ledger_lines(path: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("every ledger line is JSON"))
            .collect()
    }

    #[test]
    fn a_silent_turn_is_explained_and_names_who_was_silent() {
        let text = describe_with(
            &dispatch(DispatchError::NoOutput { agent: "財務".into(), vendor: Some("codex".into()) }),
            None,
        );
        assert!(text.contains("財務") && text.contains("codex"), "{text}");
        assert!(text.contains("沒有產生任何內容"), "{text}");
        assert!(!text.contains("還沒有白話說明"), "an explained failure must not read as unexplained: {text}");
        assert!(text.contains("原始訊息"), "the original stays underneath: {text}");
    }

    #[test]
    fn a_timeout_is_explained_without_inviting_a_blind_retry_of_side_effects() {
        let text = describe_with(&dispatch(DispatchError::Timeout("旅遊".into())), None);
        assert!(text.contains("旅遊") && text.contains("超過時限"), "{text}");
        assert!(text.contains("不會自動復原"), "{text}");
        assert!(!text.starts_with("✗ 失敗："), "the raw rendering is back: {text}");
    }

    #[test]
    fn kages_own_stop_messages_lose_the_english_wrapper() {
        for err in [
            DispatchError::Cancelled("旅遊".into()),
            DispatchError::StopUnconfirmed { agent: "旅遊".into(), message: "no ack".into() },
        ] {
            let text = describe_with(&dispatch(err), None);
            assert!(!text.contains("dispatch error"), "{text}");
            assert!(text.contains("旅遊"), "{text}");
        }
    }

    #[test]
    fn an_expired_login_shows_the_one_instruction_and_nothing_else() {
        let hint = crate::bot::claude_cli_dispatcher::AUTH_EXPIRED_HINT;
        let text = describe_with(
            &dispatch(DispatchError::Backend { agent: "總管".into(), message: hint.into() }),
            None,
        );
        assert_eq!(text, hint);
    }

    #[test]
    fn a_stale_conversation_says_what_happened_and_what_to_do() {
        let message = format!(
            "{} resumed conversation is gone; session id cleared",
            crate::bot::claude_cli_dispatcher::STALE_RESUME_MSG_PREFIX
        );
        let text = describe_with(&dispatch(DispatchError::Backend { agent: "旅遊".into(), message }), None);
        assert!(text.contains("旅遊") && text.contains("再問一次"), "{text}");
        assert!(!text.contains("還沒有白話說明"), "{text}");
    }

    #[test]
    fn a_blocked_restart_after_an_unconfirmed_stop_is_explained() {
        let message = crate::bot::codex_app_server::PRIOR_STOP_UNCONFIRMED_MSG.to_string();
        let text = describe_with(
            &dispatch(DispatchError::Backend { agent: "總管".into(), message: message.clone() }),
            None,
        );
        assert!(text.contains("總管") && text.contains(&message), "{text}");
        assert!(!text.contains("還沒有白話說明"), "{text}");
    }

    /// The reviewer weighs what the person said: the way on is to say so.
    #[test]
    fn a_turn_the_reviewer_stopped_says_what_to_do() {
        let message = format!(
            "{}\n・`rm -rf /srv/photos`（風險極高）\n要做的話，明講同意哪一件",
            crate::bot::codex_app_server::REVIEW_STOPPED_PREFIX
        );
        let text = describe_with(&dispatch(DispatchError::Backend { agent: "<app-server>".into(), message }), None);
        assert!(text.contains("rm -rf /srv/photos") && text.contains("明講"), "{text}");
        assert!(!text.contains("還沒有白話說明") && !text.contains("<app-server>"), "{text}");
    }

    #[test]
    fn explained_failures_are_not_written_to_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let path = ledger_path(dir.path());
        describe_with(&dispatch(DispatchError::Timeout("旅遊".into())), Some(&path));
        describe_with(
            &dispatch(DispatchError::NoOutput { agent: "旅遊".into(), vendor: None }),
            Some(&path),
        );
        assert!(ledger_lines(&path).is_empty(), "the ledger is only for what the list does not cover");
    }

    #[test]
    fn an_unexplained_failure_is_shown_verbatim_and_written_down() {
        let dir = tempfile::tempdir().unwrap();
        let path = ledger_path(dir.path());
        let text = describe_with(&unknown_backend(), Some(&path));
        assert!(text.contains("還沒有白話說明"), "{text}");
        assert!(text.contains("已經把它記進"), "{text}");
        assert!(text.contains("ActiveTurnNotSteerable(Compact)"), "the original must stay on screen: {text}");

        let lines = ledger_lines(&path);
        assert_eq!(lines.len(), 1, "one failure, one line");
        assert_eq!(lines[0]["agent"], "旅遊");
        assert!(lines[0]["raw"].as_str().unwrap().contains("ActiveTurnNotSteerable(Compact)"));
        assert!(lines[0]["ts"].as_str().is_some_and(|ts| ts.ends_with('Z')), "{:?}", lines[0]);

        // A second occurrence is appended, not overwritten: the count is how
        // he sees which one to write up first.
        describe_with(&unknown_backend(), Some(&path));
        assert_eq!(ledger_lines(&path).len(), 2);
    }

    #[test]
    fn failures_recorded_at_the_same_moment_each_keep_a_whole_line() {
        // Different chats fail on different workers. Every line must still
        // parse, and none may be lost.
        let dir = tempfile::tempdir().unwrap();
        let path = ledger_path(dir.path());
        let threads: Vec<_> = (0..8)
            .map(|worker| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let err = dispatch(DispatchError::Backend {
                        agent: format!("agent{worker}"),
                        message: "錯誤內容 ".repeat(400),
                    });
                    for _ in 0..40 {
                        describe_with(&err, Some(&path));
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let parsed = text
            .lines()
            .filter(|line| serde_json::from_str::<serde_json::Value>(line).is_ok())
            .count();
        assert_eq!(text.lines().count(), 8 * 40, "a record was lost or split across lines");
        assert_eq!(parsed, 8 * 40, "records interleaved into lines that no longer parse");
    }

    #[test]
    fn a_failure_outside_dispatch_is_also_written_down() {
        let dir = tempfile::tempdir().unwrap();
        let path = ledger_path(dir.path());
        let text = describe_with(&PipelineError::Audit(std::io::Error::other("disk full")), Some(&path));
        assert!(text.contains("disk full") && text.contains("還沒有白話說明"), "{text}");
        let lines = ledger_lines(&path);
        assert_eq!(lines.len(), 1);
        assert!(lines[0]["agent"].is_null());
    }

    #[test]
    fn an_unwritable_ledger_still_tells_the_person() {
        let dir = tempfile::tempdir().unwrap();
        // A file where the ledger's directory should be: create_dir_all fails.
        std::fs::write(dir.path().join("failures"), b"in the way").unwrap();
        let text = describe_with(&unknown_backend(), Some(&ledger_path(dir.path())));
        assert!(text.contains("ActiveTurnNotSteerable(Compact)"), "{text}");
        assert!(text.contains("沒能記進"), "must not claim a record that was never written: {text}");
        assert!(!text.contains("已經把它記進"), "{text}");
    }

    #[test]
    fn without_a_ledger_nothing_is_claimed_to_be_written_down() {
        let text = describe_with(&unknown_backend(), None);
        assert!(text.contains("沒能記進") && !text.contains("已經把它記進"), "{text}");
    }

    #[test]
    fn a_huge_unexplained_error_is_cut_on_screen_but_kept_whole_in_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let path = ledger_path(dir.path());
        let blob = "錯".repeat(RAW_SHOWN_MAX_CHARS * 3);
        let err = dispatch(DispatchError::Backend { agent: "旅遊".into(), message: blob.clone() });
        let text = describe_with(&err, Some(&path));
        assert!(text.chars().count() < RAW_SHOWN_MAX_CHARS + 200, "{} chars reached the screen", text.chars().count());
        assert!(text.contains("其餘在 log 裡）"), "{text}");
        assert!(ledger_lines(&path)[0]["raw"].as_str().unwrap().contains(&blob));
    }

    #[test]
    fn a_short_unexplained_error_is_not_marked_as_cut() {
        let text = describe_with(&unknown_backend(), None);
        assert!(!text.contains("其餘在 log"), "{text}");
    }

    /// The boundary: an error of exactly the on-screen limit is shown whole,
    /// so saying "the rest is in the log" would send him looking for a rest
    /// that does not exist. One character more is the first that is cut.
    #[test]
    fn an_error_of_exactly_the_screen_limit_is_whole_and_not_marked_as_cut() {
        let exact = "錯".repeat(RAW_SHOWN_MAX_CHARS);
        let text = unexplained_text(&exact, false);
        assert!(text.contains(&exact), "all of it must be on screen");
        assert!(!text.contains("其餘在 log"), "nothing was cut: {text}");

        let one_more = "錯".repeat(RAW_SHOWN_MAX_CHARS + 1);
        let text = unexplained_text(&one_more, false);
        assert!(!text.contains(&one_more), "the extra character must not reach the screen");
        assert!(text.contains("其餘在 log 裡）"), "{text}");
    }

    /// Call-site guards: the wording and the ledger are decoration unless the
    /// turn-failure path goes through this module and the ledger is installed.
    #[test]
    fn the_turn_failure_path_and_startup_are_wired_to_this_module() {
        // Production code only, comments removed: a call that has been
        // commented out still contains the needle and must not count.
        fn production(src: &str) -> String {
            src[..src.find("#[cfg(test)]").unwrap_or(src.len())]
                .lines()
                .map(|line| line.split("//").next().unwrap_or_default())
                .collect::<Vec<_>>()
                .join("\n")
        }
        let describe_call = format!("{}::describe(err)", "failure_text");
        assert!(
            production(include_str!("pipeline.rs")).contains(&describe_call),
            "describe_turn_failure no longer renders through the list"
        );
        let install_call = format!("{}::install_global(&", "failure_text");
        assert!(
            production(include_str!("teloxide_runner.rs")).contains(&install_call),
            "nothing installs the ledger at startup — unexplained failures would only be logged"
        );
        let ledger_use = format!("describe_with(err, {}.get()", "LEDGER");
        assert!(
            production(include_str!("failure_text.rs")).contains(&ledger_use),
            "describe() must hand the installed ledger to describe_with"
        );
    }

    #[test]
    fn the_ledger_lives_under_the_data_dir() {
        assert_eq!(
            ledger_path(Path::new("/data")),
            PathBuf::from("/data/failures/unexplained.jsonl")
        );
    }
}
