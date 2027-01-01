
use std::time::Duration;

use tokio::process::Command;

use crate::bot::vendor::{UpdatePlan, Vendor};

/// How long a single vendor updater may run before it is given up on.
///
/// `claude update` and `codex update` both download a binary, so this is
/// generous. It exists so one wedged updater cannot hold the button forever.
const UPDATE_TIMEOUT: Duration = Duration::from_secs(180);

/// What happened when kage tried to update one vendor's CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateResult {
    /// The updater ran and exited 0.
    Ran {
        /// Last line of its output, for the report.
        summary: String,
        /// True when kage keeps a long-lived process of this vendor, so the
        /// new binary is not in use until kage restarts.
        restart_required: bool,
    },
    /// The updater ran and failed, or could not be started at all.
    Failed {
        /// What went wrong, already trimmed for a TG message.
        message: String,
    },
    /// This vendor has no updater kage can run, and why.
    Skipped {
        /// The reason carried by [`UpdatePlan::NotApplicable`].
        why: &'static str,
    },
}

/// One vendor's outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// Which vendor.
    pub vendor: Vendor,
    /// What happened.
    pub result: UpdateResult,
}

/// Update every vendor kage knows about.
///
/// Driven by [`Vendor::ALL`] rather than a list here, so adding a vendor
/// cannot leave it silently un-updated.
pub async fn update_all() -> Vec<Outcome> {
    let mut out = Vec::new();
    for &vendor in Vendor::ALL {
        out.push(update_one(vendor).await);
    }
    out
}

/// Update one vendor's CLI, following whatever its contract entry says.
pub async fn update_one(vendor: Vendor) -> Outcome {
    let result = match vendor.update_plan() {
        UpdatePlan::NotApplicable(why) => UpdateResult::Skipped { why },
        UpdatePlan::Command {
            program,
            args,
            restart_required,
        } => run(program, args, restart_required).await,
    };
    // A version change to what is installed now was made by this updater.
    if matches!(result, UpdateResult::Ran { .. }) {
        crate::bot::cli_version::note_updater_ran(vendor).await;
    }
    Outcome { vendor, result }
}

async fn run(program: &str, args: &[&str], restart_required: bool) -> UpdateResult {
    let spawned = Command::new(program)
        .args(args)
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(UPDATE_TIMEOUT, spawned).await {
        Err(_) => UpdateResult::Failed {
            message: format!("{program} 跑超過 {} 秒，放棄", UPDATE_TIMEOUT.as_secs()),
        },
        Ok(Err(e)) => UpdateResult::Failed {
            message: format!("叫不動 {program}：{e}"),
        },
        Ok(Ok(o)) if o.status.success() => UpdateResult::Ran {
            summary: last_meaningful_line(&String::from_utf8_lossy(&o.stdout)),
            restart_required,
        },
        Ok(Ok(o)) => UpdateResult::Failed {
            message: {
                let err = String::from_utf8_lossy(&o.stderr);
                let line = last_meaningful_line(&err);
                if line.is_empty() {
                    format!("{program} 失敗（exit {:?}）", o.status.code())
                } else {
                    line
                }
            },
        },
    }
}

/// Last non-blank line, capped so a chatty updater cannot blow the TG limit.
fn last_meaningful_line(s: &str) -> String {
    let line = s.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
    let line = line.trim();
    if line.chars().count() > 160 {
        let cut: String = line.chars().take(160).collect();
        format!("{cut}…")
    } else {
        line.to_string()
    }
}

/// Render the outcomes as the TG message.
///
/// Three states per vendor on purpose, the same three the quota tag uses:
/// it worked / this vendor has no updater / it was supposed to work and did
/// not. Silence must never stand for the last two.
pub fn render(outcomes: &[Outcome]) -> String {
    let mut lines = vec!["*CLI 更新*".to_string()];
    for o in outcomes {
        let name = o.vendor.key();
        match &o.result {
            UpdateResult::Ran { summary, .. } => {
                let tail = if summary.is_empty() {
                    String::new()
                } else {
                    format!(" — {summary}")
                };
                lines.push(format!("✅ {name}{tail}"));
            }
            UpdateResult::Skipped { why } => lines.push(format!("— {name}（{why}）")),
            UpdateResult::Failed { message } => lines.push(format!("⚠️ {name} 失敗：{message}")),
        }
    }
    lines.join("\n")
}

/// Vendors whose running processes are not on the installed program.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Leftovers {
    /// A running process says its program file was replaced under it.
    pub stale: Vec<Vendor>,
    /// An updater that needs a restart ran, and a process of that vendor
    /// cannot tell whether it is on the new program.
    pub unsure: Vec<Vendor>,
}

/// Which vendors are still running an old program after `outcomes`, judged
/// from `runs` — what each agent's dispatcher says it starts
/// ([`crate::bot::dispatcher::CliRun`]).
///
/// Staleness is read from the processes rather than from the updater: an
/// updater that found nothing new leaves nothing to switch, and a program
/// replaced some other way still needs switching.
pub fn leftovers(outcomes: &[Outcome], runs: &[crate::bot::dispatcher::CliRun]) -> Leftovers {
    let restart_updated = |v: Vendor| {
        outcomes.iter().any(|o| {
            o.vendor == v
                && matches!(o.result, UpdateResult::Ran { restart_required: true, .. })
        })
    };
    let mut out = Leftovers::default();
    for &v in Vendor::ALL {
        let mine = runs.iter().filter(|r| r.vendor == v);
        if mine.clone().any(|r| r.runs_installed == Some(false)) {
            out.stale.push(v);
        } else if restart_updated(v) && mine.clone().any(|r| r.runs_installed.is_none()) {
            out.unsure.push(v);
        }
    }
    out
}

/// What the update means for the programs kage keeps running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterUpdate {
    /// No running process was left on a replaced program, so the model lists
    /// were asked again straight away; `true` when a vendor answered.
    InUse {
        /// Whether a vendor returned a model list.
        models_refreshed: bool,
    },
    /// These vendors' long-lived processes still run the program the update
    /// replaced, and kage is restarting itself once the turns in flight end.
    Restarting(Vec<Vendor>),
    /// These vendors may still run the replaced program and kage is not
    /// restarting on its own: it takes a `/restart`.
    NeedsRestart(Vec<Vendor>),
    /// These vendors' processes are stale and a restart (or deploy) was
    /// already on its way: the switch happens with it, and does not if that
    /// one is cancelled.
    WithPendingRestart(Vec<Vendor>),
}

fn vendor_names(vendors: &[Vendor]) -> String {
    vendors.iter().map(|v| v.key()).collect::<Vec<_>>().join("、")
}

/// Render the complete `/model` update workflow: vendor programs first, then
/// the live model-list refresh performed through the running dispatchers.
///
/// `false` is deliberately neutral rather than an error: an installation
/// using only alias/catalog vendors has nothing to pull, and a failed fetch
/// leaves the last good list in place.
pub fn render_with_models(outcomes: &[Outcome], after: &AfterUpdate) -> String {
    let mut text = render(outcomes);
    text.push_str("\n\n");
    match after {
        AfterUpdate::InUse { models_refreshed: true } => {
            text.push_str("✅ 模型清單已重新讀取；重新開啟 /model 即可選新模型");
        }
        AfterUpdate::InUse { models_refreshed: false } => {
            text.push_str("— 模型清單未取得新資料，保留現有清單");
        }
        AfterUpdate::Restarting(vendors) => text.push_str(&format!(
            "🔄 {} 換了新版，但 kage 開著的常駐行程還是舊的：kage 等手上的回合做完就自己重啟換上，不用另外操作。重啟後會用新版重新讀取模型清單，那時再開 /model 就有新模型。",
            vendor_names(vendors)
        )),
        AfterUpdate::WithPendingRestart(vendors) => text.push_str(&format!(
            "🔄 {} 換了新版，但 kage 開著的常駐行程還是舊的。kage 已經在準備重啟或部署，那次重啟完就會換上、並用新版重新讀取模型清單。要是那次被取消，舊版會留著，到時再按一次這個更新鈕就好。",
            vendor_names(vendors)
        )),
        AfterUpdate::NeedsRestart(vendors) => text.push_str(&format!(
            "⚠️ {} 可能還在用更新前的舊版（kage 開著同一個常駐行程，換檔案動不到它）：要重啟 kage 才會換上，要的話打 /restart。模型清單也要重啟後才會換成新版給的。",
            vendor_names(vendors)
        )),
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_vendor_is_accounted_for() {
        // Driven by Vendor::ALL, so a new vendor shows up here by itself.
        let outcomes: Vec<Outcome> = Vendor::ALL
            .iter()
            .map(|&v| Outcome {
                vendor: v,
                result: UpdateResult::Skipped { why: "測試用" },
            })
            .collect();
        let text = render(&outcomes);
        for v in Vendor::ALL {
            assert!(
                text.contains(v.key()),
                "{:?} 沒有出現在報告裡，使用者會以為它更新過了",
                v
            );
        }
    }

    #[test]
    fn a_vendor_with_no_updater_says_why_rather_than_going_quiet() {
        let text = render(&[Outcome {
            vendor: Vendor::Gemini,
            result: UpdateResult::Skipped {
                why: "沒有可以代跑的更新指令",
            },
        }]);
        assert!(text.contains("gemini"), "{text}");
        assert!(
            text.contains("沒有可以代跑的更新指令"),
            "「這家沒有」必須寫出理由，否則跟「壞掉」長得一樣：{text}"
        );
    }

    #[test]
    fn a_failure_is_never_rendered_as_a_success() {
        let text = render(&[Outcome {
            vendor: Vendor::Claude,
            result: UpdateResult::Failed {
                message: "network unreachable".into(),
            },
        }]);
        assert!(text.contains("⚠️"), "失敗必須有警示標記：{text}");
        assert!(!text.contains("✅"), "失敗不可以出現成功標記：{text}");
        assert!(text.contains("network unreachable"), "{text}");
    }

    fn ran(vendor: Vendor, restart_required: bool) -> Outcome {
        Outcome {
            vendor,
            result: UpdateResult::Ran {
                summary: "updated".into(),
                restart_required,
            },
        }
    }

    fn run(vendor: Vendor, runs_installed: Option<bool>) -> crate::bot::dispatcher::CliRun {
        crate::bot::dispatcher::CliRun {
            vendor,
            program: vendor.key().into(),
            runs_installed,
        }
    }

    #[test]
    fn a_process_on_a_replaced_program_is_left_behind() {
        let left = leftovers(
            &[ran(Vendor::Codex, true)],
            &[run(Vendor::Codex, Some(false)), run(Vendor::Codex, Some(false))],
        );
        assert_eq!(left.stale, vec![Vendor::Codex], "同一家只列一次");
        assert!(left.unsure.is_empty());
    }

    #[test]
    fn an_updater_that_changed_nothing_leaves_nothing_to_switch() {
        // `codex update` also exits 0 when it was already on the newest
        // version; a restart then would interrupt everyone for nothing.
        let left = leftovers(&[ran(Vendor::Codex, true)], &[run(Vendor::Codex, Some(true))]);
        assert_eq!(left, Leftovers::default());
    }

    #[test]
    fn a_program_replaced_outside_the_button_still_needs_switching() {
        let left = leftovers(&[], &[run(Vendor::Codex, Some(false))]);
        assert_eq!(left.stale, vec![Vendor::Codex]);
    }

    #[test]
    fn a_process_that_cannot_tell_is_unsure_only_after_a_restart_updater_ran() {
        let left = leftovers(&[ran(Vendor::Codex, true)], &[run(Vendor::Codex, None)]);
        assert_eq!(left.unsure, vec![Vendor::Codex]);
        assert!(left.stale.is_empty());

        let quiet = leftovers(&[ran(Vendor::Claude, false)], &[run(Vendor::Claude, None)]);
        assert_eq!(quiet, Leftovers::default(), "每輪重開行程的廠商不用重啟");

        let failed = Outcome {
            vendor: Vendor::Codex,
            result: UpdateResult::Failed { message: "offline".into() },
        };
        assert_eq!(leftovers(&[failed], &[run(Vendor::Codex, None)]), Leftovers::default());
    }

    #[test]
    fn a_restart_kage_starts_itself_asks_nothing_of_the_owner() {
        let text = render_with_models(
            &[ran(Vendor::Claude, false), ran(Vendor::Codex, true)],
            &AfterUpdate::Restarting(vec![Vendor::Codex]),
        );
        let notice = text.lines().find(|l| l.contains("重啟")).unwrap_or("");
        assert!(notice.contains("codex"), "{text}");
        assert!(!notice.contains("claude"), "claude 不用換，不該被列進去：{text}");
        assert!(notice.contains("自己重啟"), "{text}");
        assert!(!text.contains("/restart"), "kage 自己會重啟，不該再叫人打 /restart：{text}");
        assert!(
            !text.contains("✅ 模型清單"),
            "舊行程給的清單不是新版的，重啟前不能報成已有新模型：{text}"
        );
    }

    #[test]
    fn a_restart_kage_could_not_start_is_handed_to_the_owner() {
        let text = render_with_models(
            &[ran(Vendor::Codex, true)],
            &AfterUpdate::NeedsRestart(vec![Vendor::Codex]),
        );
        assert!(text.contains("codex"), "{text}");
        assert!(text.contains("/restart"), "{text}");
        assert!(!text.contains("✅ 模型清單"), "{text}");
    }

    #[test]
    fn a_switch_riding_on_a_restart_already_on_its_way_says_so() {
        let text = render_with_models(
            &[ran(Vendor::Codex, true)],
            &AfterUpdate::WithPendingRestart(vec![Vendor::Codex]),
        );
        assert!(text.contains("codex"), "{text}");
        assert!(text.contains("已經在準備"), "要講是跟著已經在路上的那次重啟：{text}");
        assert!(text.contains("再按一次"), "那次被取消時要知道怎麼補：{text}");
        assert!(!text.contains("✅ 模型清單"), "{text}");
    }

    #[test]
    fn nothing_left_on_an_old_program_means_no_restart_talk() {
        let text = render_with_models(
            &[ran(Vendor::Claude, false), ran(Vendor::Codex, true)],
            &AfterUpdate::InUse { models_refreshed: true },
        );
        assert!(!text.contains("重啟"), "沒有行程留在舊版就不用重啟：{text}");
    }

    #[test]
    fn a_chatty_updater_cannot_blow_the_message_limit() {
        let long = "x".repeat(5000);
        assert!(last_meaningful_line(&long).chars().count() <= 161);
    }

    #[test]
    fn the_summary_is_the_last_useful_line_not_the_first() {
        // Updaters print progress; the interesting part is the end.
        assert_eq!(
            last_meaningful_line("downloading\ninstalling\n\nupdated to 9.9.9\n\n"),
            "updated to 9.9.9"
        );
    }

    #[test]
    fn complete_report_names_the_model_list_refresh() {
        let text = render_with_models(&[], &AfterUpdate::InUse { models_refreshed: true });
        assert!(text.contains("模型清單已重新讀取"), "{text}");
        assert!(text.contains("/model"), "更新後要告訴使用者去哪裡選：{text}");

        let stale = render_with_models(&[], &AfterUpdate::InUse { models_refreshed: false });
        assert!(stale.contains("保留現有清單"), "{stale}");
        assert!(!stale.contains("✅ 模型清單"), "沒抓到新資料不能報成功：{stale}");

        let later = render_with_models(&[], &AfterUpdate::Restarting(vec![Vendor::Codex]));
        assert!(later.contains("模型清單"), "重啟時也要講清單何時更新：{later}");
        assert!(later.contains("/model"), "{later}");
    }
}
