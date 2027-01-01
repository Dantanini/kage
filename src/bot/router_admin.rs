
use crate::bot::model_admin::ModelCallback;
use crate::bot::vendor::Vendor;
use crate::router::factory::Availability;
use crate::router::follow::{HandOver, InForce};
use crate::router::selection::{ClassifierChoice, ClassifierSlot};

/// Label of the button that opens this screen from every `/model` keyboard.
pub const ROUTER_BUTTON: &str = "🧭 分流模型";

/// Label of the button that tries the startup setting again while a stand-in
/// is classifying. The hand-over notice names it, so both read this.
pub const RETRY_BUTTON: &str = "↩ 重試啟動設定";

/// One keyboard row: `(label, callback_data)`.
pub type Row = (String, String);

/// How a setting is named to the owner.
pub fn choice_label(choice: ClassifierChoice) -> String {
    match choice {
        ClassifierChoice::Off => "關閉".to_string(),
        ClassifierChoice::Vendor(v) => v.key().to_string(),
    }
}

/// The 分流 screen: current setting, then one button per vendor this machine
/// can run (`probe`), off, back-to-startup (only when there is a pick to
/// forget, or a stand-in to send home) and cancel. Vendors it cannot run are
/// named in the text with the reason instead of being offered.
pub fn menu(slot: &ClassifierSlot, probe: fn(Vendor) -> Availability) -> (String, Vec<Row>) {
    let status = slot.status();
    let source = if status.picked { "/model 選的" } else { "啟動設定" };
    let mut text = format!(
        "🧭 分流：General 裡沒指定對象的訊息，由誰判斷交給哪個 agent\n目前：{}（{source}）",
        choice_label(status.active)
    );
    let stand_in = slot.standing_in();
    if let Some(stand_in) = stand_in {
        text.push_str(&format!(
            "\n⚠️ {} 連續失敗，目前由 {} 代班（跟主 agent 同一家）；按「重試啟動設定」或重啟後會先再試原設定",
            choice_label(status.active),
            stand_in.key()
        ));
    }
    let ticked = |choice: ClassifierChoice, label: String| -> Row {
        let label = if choice == status.active { format!("✓ {label}") } else { label };
        (label, ModelCallback::RouterPick { choice }.to_data())
    };
    let mut rows: Vec<Row> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for v in Vendor::ALL {
        match probe(*v) {
            Availability::Ready => {
                let choice = ClassifierChoice::Vendor(*v);
                rows.push(ticked(choice, choice_label(choice)));
            }
            Availability::Missing(why) => missing.push(format!("{}（{why}）", v.key())),
        }
    }
    if !missing.is_empty() {
        text.push_str(&format!("\n此環境不能用：{}", missing.join("、")));
    }
    rows.push(ticked(
        ClassifierChoice::Off,
        "🚫 關閉分流（一律交給預設 agent）".to_string(),
    ));
    if status.picked {
        rows.push(("↩ 回到啟動設定".to_string(), ModelCallback::RouterClear.to_data()));
    } else if stand_in.is_some() {
        // The same action, offered while a stand-in is classifying: it
        // rebuilds the startup setting, so the configured backend is tried
        // again. Picking that vendor's own button is not a substitute — it
        // would save a pick, and a pick is never replaced when it fails.
        rows.push((RETRY_BUTTON.to_string(), ModelCallback::RouterClear.to_data()));
    }
    rows.push(("✗ 取消".to_string(), ModelCallback::Cancel.to_data()));
    (text, rows)
}

/// What the chat is told when a stand-in takes over: who stopped answering,
/// who classifies now, and where the button that tries the original again is.
pub fn hand_over_notice(event: &HandOver) -> String {
    format!(
        "⚠️ 分流後端 {} 連續失敗 {} 次，已改由 {} 代班（跟主 agent 同一家）。\n\
         General 裡沒指定對象的訊息照常分派；重啟後會先再試原設定。\n\
         想現在重試：/model → {ROUTER_BUTTON} →「{RETRY_BUTTON}」",
        event.configured.key(),
        event.failures,
        event.now.key()
    )
}

/// How long to wait before posting the hand-over notice again after the
/// `failed`-th refused send: a minute, doubling, half an hour at most.
pub fn hand_over_retry_pause(failed: u32) -> std::time::Duration {
    let minutes = 1u64 << failed.saturating_sub(1).min(5);
    std::time::Duration::from_secs(60 * minutes.min(30))
}

/// How [`post_hand_over`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Posted {
    /// The notice went out.
    Delivered,
    /// The routing was changed by hand first; the notice was no longer true.
    Dropped,
}

/// Post the hand-over notice: `send` is tried until it reports the message
/// delivered, waiting `pause(n)` after the n-th refusal, and given up as soon
/// as the hand-over is no longer [`InForce`].
pub async fn post_hand_over<F, Fut>(
    in_force: &InForce,
    pause: fn(u32) -> std::time::Duration,
    send: F,
) -> Posted
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let mut failed = 0u32;
    loop {
        // On purpose no limit on tries: the stand-in classifies until the
        // next restart, so the notice stays true and owed for as long as this
        // loop can run; the pauses grow to half an hour.
        if !in_force.holds() {
            return Posted::Dropped;
        }
        if send().await {
            return Posted::Delivered;
        }
        failed = failed.saturating_add(1);
        tokio::time::sleep(pause(failed)).await;
    }
}

/// Act on a pick. A vendor this machine cannot run is refused here as well as
/// left off the screen — `callback_data` is a string anyone can send back.
pub fn apply_pick(
    slot: &ClassifierSlot,
    choice: ClassifierChoice,
    probe: fn(Vendor) -> Availability,
) -> String {
    if let ClassifierChoice::Vendor(v) = choice {
        if let Availability::Missing(why) = probe(v) {
            return format!("⚠️ 這個環境不能用 {}：{why}\n分流沒有變更", v.key());
        }
    }
    match slot.set(choice) {
        Err(e) => format!("⚠️ 分流沒有變更：{e}"),
        Ok(()) => {
            let head = match choice {
                ClassifierChoice::Off => {
                    "✅ 分流已關閉：General 裡沒指定對象的訊息一律交給預設 agent".to_string()
                }
                ClassifierChoice::Vendor(_) => format!("✅ 分流 → {}", choice_label(choice)),
            };
            format!("{head}\n已生效，下一則訊息起適用（已存檔，重啟後仍有效）")
        }
    }
}

/// Forget the pick and follow the startup environment again.
pub fn apply_clear(slot: &ClassifierSlot) -> String {
    match slot.clear() {
        Ok(active) => format!("↩ 分流回到啟動設定：{}（已生效）", choice_label(active)),
        Err(e) => format!("⚠️ 分流沒有變更：{e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::selection::{Resolver, SlotStatus, CHOICE_FILE};
    use crate::router::{Classifier, MockClassifier};
    use std::sync::Arc;

    fn env_gemini() -> anyhow::Result<ClassifierChoice> {
        Ok(ClassifierChoice::Vendor(Vendor::Gemini))
    }
    fn env_broken() -> anyhow::Result<ClassifierChoice> {
        anyhow::bail!("unknown KAGE_CLASSIFIER: bogus")
    }
    fn build_named(v: Vendor) -> anyhow::Result<Arc<dyn Classifier>> {
        Ok(Arc::new(MockClassifier::returning(v.key(), 1.0)))
    }
    fn all_ready(_: Vendor) -> Availability {
        Availability::Ready
    }
    /// A family-style machine: no Gemini installed.
    fn no_gemini(v: Vendor) -> Availability {
        match v {
            Vendor::Gemini => Availability::Missing("找不到 gemini.js".into()),
            Vendor::Claude | Vendor::Codex => Availability::Ready,
        }
    }
    fn slot_in(dir: &tempfile::TempDir, env_choice: fn() -> anyhow::Result<ClassifierChoice>) -> ClassifierSlot {
        ClassifierSlot::boot_with(
            dir.path().join(CHOICE_FILE),
            Resolver { env_choice, build: build_named },
        )
        .unwrap()
    }
    fn pick(v: Vendor) -> String {
        ModelCallback::RouterPick { choice: ClassifierChoice::Vendor(v) }.to_data()
    }
    fn data(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|(_, d)| d.as_str()).collect()
    }
    async fn who(slot: &ClassifierSlot) -> Option<String> {
        match slot.current() {
            None => None,
            Some(c) => Some(c.classify("x", &["claude", "codex", "gemini"]).await.unwrap().agent),
        }
    }

    #[test]
    fn the_menu_offers_every_vendor_this_machine_can_run_then_off_and_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let slot = slot_in(&dir, env_gemini);
        let (text, rows) = menu(&slot, all_ready);
        let mut expected: Vec<String> = Vendor::ALL.iter().map(|v| pick(*v)).collect();
        expected.push(ModelCallback::RouterPick { choice: ClassifierChoice::Off }.to_data());
        expected.push(ModelCallback::Cancel.to_data());
        assert_eq!(data(&rows), expected.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(text.contains("目前：gemini（啟動設定）"), "{text}");
        assert!(!text.contains("不能用"), "{text}");
    }

    /// When the configured backend kept failing and another vendor is
    /// classifying in its place, the screen says so — "目前：gemini" alone
    /// would name a backend that is no longer the one answering.
    #[tokio::test]
    async fn the_menu_says_when_another_vendor_is_standing_in() {
        fn build_gemini_down(v: Vendor) -> anyhow::Result<Arc<dyn Classifier>> {
            match v {
                Vendor::Gemini => Ok(Arc::new(MockClassifier {
                    response: Err(crate::router::ClassifierError::Api("down".into())),
                })),
                Vendor::Claude | Vendor::Codex => build_named(v),
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let slot = ClassifierSlot::boot_with(
            dir.path().join(CHOICE_FILE),
            Resolver { env_choice: env_gemini, build: build_gemini_down },
        )
        .unwrap()
        .following(Arc::new(|| Box::pin(async { Some(Vendor::Codex) })));
        let clear = ModelCallback::RouterClear.to_data();
        let (before, rows) = menu(&slot, all_ready);
        assert!(!before.contains("代班"), "{before}");
        assert!(!data(&rows).contains(&clear.as_str()), "nothing to retry yet");
        for _ in 0..crate::router::follow::STRIKES {
            let _ = slot.current().unwrap().classify("x", &["claude", "codex", "gemini"]).await;
        }
        let (text, rows) = menu(&slot, all_ready);
        assert!(text.contains("目前：gemini（啟動設定）"), "the setting itself is unchanged: {text}");
        assert!(text.contains("gemini 連續失敗，目前由 codex 代班"), "{text}");
        // The way back without a restart: a button that tries the startup
        // setting again. Picking the configured vendor instead would save it
        // as a pick, and a pick is never replaced when it fails.
        let retry: Vec<&Row> = rows.iter().filter(|(_, d)| *d == clear).collect();
        assert_eq!(retry.len(), 1, "{rows:?}");
        assert!(retry[0].0.contains("重試"), "{rows:?}");
        let said = apply_clear(&slot);
        assert!(said.contains("gemini"), "{said}");
        assert_eq!(slot.standing_in(), None, "the configured backend is in place again");
        assert!(!slot.status().picked, "retrying must not turn the setting into a pick");
        assert!(!dir.path().join(CHOICE_FILE).exists());
        assert!(slot.current().unwrap().classify("x", &["claude", "codex", "gemini"]).await.is_err(),
            "the next message goes to the configured backend, which is asked afresh");
        let (after, rows) = menu(&slot, all_ready);
        assert!(!after.contains("代班"), "{after}");
        assert!(!data(&rows).contains(&clear.as_str()));
    }

    #[test]
    fn a_vendor_this_machine_cannot_run_is_explained_not_offered() {
        let dir = tempfile::tempdir().unwrap();
        let slot = slot_in(&dir, env_gemini);
        let (text, rows) = menu(&slot, no_gemini);
        let offered = data(&rows);
        assert!(!offered.contains(&pick(Vendor::Gemini).as_str()), "{offered:?}");
        assert!(offered.contains(&pick(Vendor::Claude).as_str()));
        assert!(offered.contains(&pick(Vendor::Codex).as_str()));
        assert!(text.contains("此環境不能用：gemini（找不到 gemini.js）"), "{text}");
    }

    #[test]
    fn the_setting_in_force_is_ticked_and_only_that_one() {
        let dir = tempfile::tempdir().unwrap();
        let slot = slot_in(&dir, env_gemini);
        let ticked = |rows: &[Row]| -> Vec<String> {
            rows.iter().filter(|(l, _)| l.starts_with("✓ ")).map(|(_, d)| d.clone()).collect()
        };
        assert_eq!(ticked(&menu(&slot, all_ready).1), vec![pick(Vendor::Gemini)]);
        slot.set(ClassifierChoice::Off).unwrap();
        assert_eq!(
            ticked(&menu(&slot, all_ready).1),
            vec![ModelCallback::RouterPick { choice: ClassifierChoice::Off }.to_data()]
        );
    }

    #[test]
    fn back_to_startup_is_offered_only_when_there_is_a_pick_to_forget() {
        let dir = tempfile::tempdir().unwrap();
        let slot = slot_in(&dir, env_gemini);
        let clear = ModelCallback::RouterClear.to_data();
        assert!(!data(&menu(&slot, all_ready).1).contains(&clear.as_str()));
        slot.set(ClassifierChoice::Vendor(Vendor::Claude)).unwrap();
        let (text, rows) = menu(&slot, all_ready);
        let offered = data(&rows);
        assert!(offered.contains(&clear.as_str()), "{offered:?}");
        assert_eq!(offered.last(), Some(&ModelCallback::Cancel.to_data().as_str()));
        assert!(text.contains("目前：claude（/model 選的）"), "{text}");
    }

    #[tokio::test]
    async fn a_pick_switches_the_live_classifier_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let slot = slot_in(&dir, env_gemini);
        let reply = apply_pick(&slot, ClassifierChoice::Vendor(Vendor::Claude), all_ready);
        assert_eq!(who(&slot).await.as_deref(), Some("claude"));
        assert!(reply.starts_with("✅ 分流 → claude"), "{reply}");
        assert!(reply.contains("重啟後仍有效"), "{reply}");
    }

    #[tokio::test]
    async fn picking_off_stops_routing_and_says_where_messages_go() {
        let dir = tempfile::tempdir().unwrap();
        let slot = slot_in(&dir, env_gemini);
        let reply = apply_pick(&slot, ClassifierChoice::Off, no_gemini);
        assert!(slot.current().is_none());
        assert!(reply.starts_with("✅ 分流已關閉"), "{reply}");
        assert!(reply.contains("重啟後仍有效"), "{reply}");
    }

    #[tokio::test]
    async fn a_forged_pick_for_a_vendor_this_machine_cannot_run_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let slot = slot_in(&dir, env_gemini);
        slot.set(ClassifierChoice::Vendor(Vendor::Claude)).unwrap();
        let reply = apply_pick(&slot, ClassifierChoice::Vendor(Vendor::Gemini), no_gemini);
        assert_eq!(who(&slot).await.as_deref(), Some("claude"), "nothing may change");
        assert!(reply.starts_with("⚠️"), "{reply}");
        assert!(reply.contains("找不到 gemini.js"), "{reply}");
        assert!(reply.contains("沒有變更"), "{reply}");
    }

    #[tokio::test]
    async fn a_pick_that_fails_to_save_is_reported_as_no_change() {
        let dir = tempfile::tempdir().unwrap();
        let slot = ClassifierSlot::boot_with(
            dir.path().join("missing").join(CHOICE_FILE),
            Resolver { env_choice: env_gemini, build: build_named },
        )
        .unwrap();
        let reply = apply_pick(&slot, ClassifierChoice::Vendor(Vendor::Claude), all_ready);
        assert_eq!(who(&slot).await.as_deref(), Some("gemini"));
        assert!(reply.starts_with("⚠️ 分流沒有變更"), "{reply}");
    }

    #[tokio::test]
    async fn clearing_returns_to_the_startup_setting_and_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let slot = slot_in(&dir, env_gemini);
        slot.set(ClassifierChoice::Vendor(Vendor::Claude)).unwrap();
        let reply = apply_clear(&slot);
        assert_eq!(who(&slot).await.as_deref(), Some("gemini"));
        assert_eq!(
            slot.status(),
            SlotStatus { active: ClassifierChoice::Vendor(Vendor::Gemini), picked: false }
        );
        assert!(reply.starts_with("↩ 分流回到啟動設定：gemini"), "{reply}");
    }

    #[tokio::test]
    async fn a_clear_that_cannot_resolve_the_startup_setting_is_reported_as_no_change() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(CHOICE_FILE), r#"{"backend":"claude"}"#).unwrap();
        let slot = slot_in(&dir, env_broken);
        let reply = apply_clear(&slot);
        assert_eq!(who(&slot).await.as_deref(), Some("claude"));
        assert!(reply.starts_with("⚠️ 分流沒有變更"), "{reply}");
        assert!(reply.contains("bogus"), "{reply}");
    }

    /// The notice has to be enough on its own: which backend stopped, which
    /// vendor answers now, and the way back — named by the labels the
    /// buttons really carry.
    #[tokio::test]
    async fn the_hand_over_notice_names_both_vendors_and_the_buttons_that_lead_back() {
        let event = HandOver { configured: Vendor::Gemini, now: Vendor::Codex, failures: 3 };
        let text = hand_over_notice(&event);
        assert!(text.contains("gemini 連續失敗 3 次"), "{text}");
        assert!(text.contains("改由 codex 代班"), "{text}");
        assert!(text.contains(ROUTER_BUTTON), "{text}");
        // The retry label is read off the screen a stand-in produces, so the
        // notice cannot name a button that is not there.
        fn build_gemini_down(v: Vendor) -> anyhow::Result<Arc<dyn Classifier>> {
            match v {
                Vendor::Gemini => Ok(Arc::new(MockClassifier {
                    response: Err(crate::router::ClassifierError::Api("down".into())),
                })),
                Vendor::Claude | Vendor::Codex => build_named(v),
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let slot = ClassifierSlot::boot_with(
            dir.path().join(CHOICE_FILE),
            Resolver { env_choice: env_gemini, build: build_gemini_down },
        )
        .unwrap()
        .following(Arc::new(|| Box::pin(async { Some(Vendor::Codex) })));
        for _ in 0..crate::router::follow::STRIKES {
            let _ = slot.current().unwrap().classify("x", &["claude", "codex", "gemini"]).await;
        }
        let (_, rows) = menu(&slot, all_ready);
        let clear = ModelCallback::RouterClear.to_data();
        let retry = rows.iter().find(|(_, d)| *d == clear).expect("the retry button");
        assert!(text.contains(&format!("「{}」", retry.0)), "{text} / {rows:?}");
    }

    fn no_pause(_: u32) -> std::time::Duration {
        std::time::Duration::ZERO
    }

    /// A send Telegram refused is tried again until it goes out — the notice
    /// is said once, so a refused send must not be the end of it.
    #[tokio::test]
    async fn a_refused_notice_is_posted_again_until_it_goes_out() {
        use std::sync::atomic::{AtomicU32, Ordering};
        static PAUSES: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
        fn noted(failed: u32) -> std::time::Duration {
            PAUSES.lock().unwrap().push(failed);
            std::time::Duration::ZERO
        }
        let sends = AtomicU32::new(0);
        let in_force = InForce::default();
        let outcome = post_hand_over(&in_force, noted, || async {
            sends.fetch_add(1, Ordering::SeqCst) + 1 >= 3
        })
        .await;
        assert_eq!(outcome, Posted::Delivered);
        assert_eq!(sends.load(Ordering::SeqCst), 3, "two refusals, then delivered — and no send after that");
        assert_eq!(*PAUSES.lock().unwrap(), vec![1, 2], "each refusal is followed by its own pause");
    }

    /// Once the routing has been changed by hand the notice is no longer
    /// true: it is not posted, not even a first time.
    #[tokio::test]
    async fn a_notice_that_no_longer_holds_is_not_posted() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let sends = AtomicU32::new(0);
        let in_force = InForce::default();
        in_force.end();
        let outcome = post_hand_over(&in_force, no_pause, || async {
            sends.fetch_add(1, Ordering::SeqCst);
            true
        })
        .await;
        assert_eq!(outcome, Posted::Dropped);
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        // Changed while a refused send is waiting for its next try.
        let sends = AtomicU32::new(0);
        let in_force = InForce::default();
        let outcome = post_hand_over(&in_force, no_pause, || async {
            sends.fetch_add(1, Ordering::SeqCst);
            in_force.end();
            false
        })
        .await;
        assert_eq!(outcome, Posted::Dropped);
        assert_eq!(sends.load(Ordering::SeqCst), 1, "not tried again after the change");
    }

    #[test]
    fn the_pause_between_tries_starts_at_a_minute_and_stops_growing_at_half_an_hour() {
        let secs: Vec<u64> = (1..=8).map(|n| hand_over_retry_pause(n).as_secs()).collect();
        assert_eq!(secs, vec![60, 120, 240, 480, 960, 1800, 1800, 1800]);
        assert_eq!(hand_over_retry_pause(0).as_secs(), 60, "never no pause at all");
        assert_eq!(hand_over_retry_pause(u32::MAX).as_secs(), 1800);
    }

    #[test]
    fn off_is_named_in_words_and_vendors_by_their_key() {
        assert_eq!(choice_label(ClassifierChoice::Off), "關閉");
        for v in Vendor::ALL {
            assert_eq!(choice_label(ClassifierChoice::Vendor(*v)), v.key());
        }
    }
}
