use super::*;
use chrono::{TimeZone, Timelike};
use std::cell::Cell;

fn local(hour: u32) -> DateTime<Utc> {
    crate::cron::taipei_offset()
        .with_ymd_and_hms(2032, 4, 8, hour, 0, 0)
        .unwrap()
        .with_timezone(&Utc)
}

fn source() -> Source {
    Source {
        chat_id: -427,
        thread_id: Some(81),
        message_id: 290,
        user_id: Some(306),
        role: "primary".into(),
        owner: true,
    }
}

fn open(runtime: &Runtime, kind: &str, now: DateTime<Utc>) -> String {
    let about = match kind {
        "claim" => "The Quartz shuttle departs at 15:30.",
        "decision" => "Choose a 《Quartz》 shuttle route.",
        _ => "When does the Quartz shuttle depart?",
    };
    let (_, markers) = extract_markers(&format!("[KAGE_LOOP: kind={kind}, about={about}]"));
    runtime
        .apply_turn("dispatch", &source(), &markers, now)
        .unwrap();
    runtime.snapshot().loops[0].id.clone()
}

fn message(at: DateTime<Utc>) -> Change {
    let mut from = source();
    from.message_id += 1;
    Change::telegram(&from, at, "The Quartz shuttle departs at 16:30.", None)
}

fn settings() -> Settings {
    Settings {
        enabled: true,
        ..Settings::default()
    }
}

async fn sweep(
    runtime: &Runtime,
    at: DateTime<Utc>,
    verdict: &str,
    judgments: &Cell<usize>,
    sent: &std::cell::RefCell<Vec<Delivery>>,
    audit: &dyn AuditSink,
) {
    runtime
        .sweep(
            SweepContext {
                reason: Trigger::Fixed(at),
                now: at,
                owner_dm: Some(306),
                audit,
            },
            None,
            |candidates| async move {
                judgments.set(judgments.get() + 1);
                let candidate: &Candidate = &candidates[0];
                Ok(serde_json::json!([{
                    "loop_id": candidate.item.id,
                    "verdict": verdict,
                    "headline": "The Quartz shuttle departs at 16:30.",
                    "evidence": [candidate.changes[0].reference.id],
                    "decision_options": [],
                    "confidence": 0.95
                }])
                .to_string())
            },
            |delivery| async move {
                sent.borrow_mut().push(delivery);
                Ok(305)
            },
            || at,
        )
        .await;
}

#[test]
fn markers_are_stripped_and_only_three_are_kept_with_their_ttls() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    let processed = crate::bot::agent_reply::process(
        "Waiting for the source.\n[KAGE_LOOP: kind=question, about=Quartz shuttle]\n\
         [KAGE_LOOP: kind=claim, about=Plume ferry, platform 7, expires=2d]\n\
         [KAGE_LOOP: kind=decision, about=Birch route]\n\
         [KAGE_LOOP: kind=question, about=Slate bus]\n\
         [KAGE_LOOP: kind=invalid, about=Hidden]\nFinal line.",
        local(9),
        0,
        None,
    );
    assert_eq!(processed.text, "Waiting for the source.\nFinal line.");
    runtime
        .apply_turn("dispatch", &source(), &processed.loop_markers, local(9))
        .unwrap();
    let reopened = Runtime::open(dir.path(), settings(), local(10)).unwrap();
    let loops = reopened.snapshot().loops;
    assert_eq!(loops.len(), 3);
    assert_eq!(loops[0].source, source());
    assert_eq!(loops[1].about, "Plume ferry, platform 7");
    assert_eq!(
        loops
            .iter()
            .map(|item| (item.expires_at - item.created_at).num_days())
            .collect::<Vec<_>>(),
        [14, 2, 7]
    );
    assert_eq!(
        crate::bot::stream::strip_split_markers("Waiting\n[KAGE_LO"),
        "Waiting\n"
    );
}

#[tokio::test]
async fn an_unanswered_question_gets_one_reply_to_the_original_message() {
    let dir = tempfile::tempdir().unwrap();
    let audit = crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap();
    let at = local(9);
    let runtime = Runtime::open(dir.path(), settings(), at).unwrap();
    open(&runtime, "question", at);
    let judgments = Cell::new(0);
    let sent = std::cell::RefCell::new(Vec::new());
    runtime.observe(message(local(10))).unwrap();
    sweep(&runtime, local(11), "resolved", &judgments, &sent, &audit).await;
    assert_eq!(judgments.get(), 1);
    assert_eq!(sent.borrow()[0].source, source());
    assert!(sent.borrow()[0].text.contains("16:30"));
    assert_eq!(runtime.snapshot().loops[0].status, Status::Resolved);
    drop(runtime);
    let runtime = Runtime::open(dir.path(), settings(), local(12)).unwrap();
    runtime.observe(message(local(12))).unwrap();
    sweep(&runtime, local(13), "resolved", &judgments, &sent, &audit).await;
    assert_eq!(sent.borrow().len(), 1);
    assert_eq!(judgments.get(), 1);
}

#[tokio::test]
async fn a_correction_ignores_the_daily_cap_and_is_available_in_its_topic() {
    let dir = tempfile::tempdir().unwrap();
    let audit = crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap();
    let runtime = Runtime::open(
        dir.path(),
        Settings {
            daily_cap: 0,
            ..settings()
        },
        local(9),
    )
    .unwrap();
    open(&runtime, "claim", local(9));
    runtime.observe(message(local(10))).unwrap();
    let sent = std::cell::RefCell::new(Vec::new());
    sweep(
        &runtime,
        local(11),
        "corrected",
        &Cell::new(0),
        &sent,
        &audit,
    )
    .await;
    assert_eq!(sent.borrow().len(), 1);
    let context = runtime.turn_context("dispatch", &source(), local(12));
    assert!(context.contains("16:30"));
    let mut other = source();
    other.thread_id = Some(84);
    assert!(runtime
        .turn_context("dispatch", &other, local(12))
        .is_empty());
}

#[tokio::test]
async fn quiet_hours_defer_delivery_without_using_the_model_again() {
    let dir = tempfile::tempdir().unwrap();
    let audit = crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(20)).unwrap();
    open(&runtime, "question", local(20));
    runtime.observe(message(local(22))).unwrap();
    let sent = std::cell::RefCell::new(Vec::new());
    let judgments = Cell::new(0);
    sweep(&runtime, local(23), "resolved", &judgments, &sent, &audit).await;
    assert_eq!(
        sent.borrow().len(),
        0,
        "quiet hours must block the real send"
    );
    assert_eq!(judgments.get(), 1);
    drop(runtime);
    let next_day = local(9) + chrono::Days::new(1);
    let runtime = Runtime::open(dir.path(), settings(), next_day).unwrap();
    sweep(&runtime, next_day, "resolved", &judgments, &sent, &audit).await;
    assert_eq!(sent.borrow().len(), 1);
    assert_eq!(judgments.get(), 1);
}

#[tokio::test]
async fn an_owner_closure_wins_even_after_model_judgment_started() {
    let dir = tempfile::tempdir().unwrap();
    let audit = crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    let id = open(&runtime, "question", local(9));
    runtime.observe(message(local(10))).unwrap();
    let (_, close) = extract_markers(&format!("[KAGE_LOOP_CLOSE: id={id}]"));
    let at = local(11);
    let sent = Cell::new(false);
    runtime
        .sweep(
            SweepContext {
                reason: Trigger::Fixed(at),
                now: at,
                owner_dm: Some(306),
                audit: &audit,
            },
            None,
            |candidates| {
                let inner = &runtime;
                let close = &close;
                async move {
                    let mut later = source();
                    later.message_id += 2;
                    inner.apply_turn("dispatch", &later, close, at).unwrap();
                    Ok(serde_json::json!([{
                        "loop_id": candidates[0].item.id,
                        "verdict": "resolved",
                        "headline": "The shuttle departs at 16:30.",
                        "evidence": [candidates[0].changes[0].reference.id],
                        "decision_options": [],
                        "confidence": 1.0
                    }])
                    .to_string())
                }
            },
            |_| async {
                sent.set(true);
                Ok(308)
            },
            || at,
        )
        .await;
    assert!(!sent.get(), "send must recheck current loop state");
    assert_eq!(runtime.snapshot().loops[0].status, Status::Dismissed);
}

#[tokio::test]
async fn an_unchanged_sweep_does_not_judge_or_send_and_is_audited() {
    let dir = tempfile::tempdir().unwrap();
    let audit = crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    open(&runtime, "question", local(9));
    let sent = std::cell::RefCell::new(Vec::new());
    let judgments = Cell::new(0);
    let at = local(10);
    runtime
        .sweep(
            SweepContext {
                reason: Trigger::Fixed(at),
                now: at,
                owner_dm: Some(306),
                audit: &audit,
            },
            None,
            |_| async {
                judgments.set(judgments.get() + 1);
                Ok("[]".into())
            },
            |delivery| async {
                sent.borrow_mut().push(delivery);
                Ok(300)
            },
            || at,
        )
        .await;
    assert!(sent.borrow().is_empty());
    assert_eq!(
        judgments.get(),
        0,
        "unchanged sweep must skip the actual judgment callback"
    );
    let lines = std::fs::read_to_string(audit.raw_path_for(local(10))).unwrap();
    let row: serde_json::Value = serde_json::from_str(lines.trim()).unwrap();
    assert_eq!(row["data"]["candidate_count"], 0);
    assert_eq!(row["data"]["outcomes"][0]["reason"], "no_changes");
}

#[test]
fn a_reply_with_a_previously_sent_key_is_blocked_even_if_the_loop_is_open() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    open(&runtime, "question", local(9));
    let item = runtime.snapshot().loops[0].clone();
    assert_eq!(
        send_gate(
            &item,
            &resolved(local(10)),
            &runtime.settings,
            local(11),
            true,
            0,
            Some(306)
        ),
        Err(Block::Duplicate)
    );
}

fn resolved(at: DateTime<Utc>) -> Judged {
    Judged {
        verdict: Verdict::Resolved,
        headline: "The result is confirmed.".into(),
        evidence: vec![message(at)],
        decision_options: Vec::new(),
        confidence: 0.9,
        private: false,
    }
}

#[test]
fn mail_is_usable_only_for_the_owner_and_directs_a_group_reply_to_their_dm() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    open(&runtime, "question", local(9));
    let mut item = runtime.snapshot().loops[0].clone();
    let mut judged = resolved(local(10));
    judged.evidence = vec![Change::mail(crate::mail::MailItem {
        id: "parcel-8".into(),
        from: "Quartz Transit".into(),
        subject: "Quartz timetable".into(),
        snippet: "The shuttle departs at 16:30.".into(),
        received_ms: local(10).timestamp_millis(),
        labels: Vec::new(),
    })
    .unwrap()];
    let gate = |item: &OpenLoop, owner_dm| {
        send_gate(
            item,
            &judged,
            &runtime.settings,
            local(11),
            false,
            0,
            owner_dm,
        )
    };
    let target = gate(&item, Some(306)).unwrap();
    assert_eq!(target.chat_id, 306);
    assert_eq!(target.thread_id, None);
    assert_eq!(gate(&item, Some(701)), Err(Block::PrivateEvidence));
    assert_eq!(gate(&item, None), Err(Block::PrivateEvidence));
    item.source.owner = false;
    assert_eq!(gate(&item, Some(306)), Err(Block::PrivateEvidence));
}

#[test]
fn fixed_slots_and_quiet_debounce_fire_once() {
    let dir = tempfile::tempdir().unwrap();
    let at = local(8);
    let runtime = Runtime::open(dir.path(), settings(), at).unwrap();
    assert_eq!(runtime.due(local(9)), Some(Trigger::Fixed(local(9))));
    assert_eq!(runtime.due(local(8)), None);
    let last = local(8).with_minute(5).unwrap();
    runtime.observe(message(last)).unwrap();
    let mut active_elsewhere = source();
    active_elsewhere.thread_id = Some(89);
    runtime
        .observe(Change::telegram(
            &active_elsewhere,
            local(8).with_minute(34).unwrap(),
            "Plume ferry",
            None,
        ))
        .unwrap();
    assert_eq!(runtime.due(local(8).with_minute(34).unwrap()), None);
    assert_eq!(
        runtime.due(local(8).with_minute(35).unwrap()),
        Some(Trigger::Quiet {
            topic: source().topic(),
            at: last
        })
    );
}

#[tokio::test]
async fn a_private_batch_cannot_send_to_the_original_group_even_if_the_verdict_cites_chat() {
    let dir = tempfile::tempdir().unwrap();
    let audit = crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    open(&runtime, "claim", local(9));
    runtime.observe(message(local(10))).unwrap();
    let at = local(11);
    let mail = crate::mail::MailItem {
        id: "mail-702".into(),
        from: "Quartz Transit".into(),
        subject: "Quartz shuttle timetable".into(),
        snippet: "The shuttle departs at 16:30.".into(),
        received_ms: local(10).timestamp_millis(),
        labels: Vec::new(),
    };
    let delivered = std::cell::RefCell::new(None);
    runtime
        .sweep(
            SweepContext {
                reason: Trigger::Fixed(at),
                now: at,
                owner_dm: Some(306),
                audit: &audit,
            },
            Some(Ok(vec![mail])),
            |candidates| async move {
                let candidate = &candidates[0];
                assert_eq!(candidate.changes.len(), 2);
                Ok(serde_json::json!([{
                    "loop_id": candidate.item.id,
                    "verdict": "corrected",
                    "headline": "The Quartz shuttle departs at 16:30.",
                    "evidence": [message(local(10)).reference.id],
                    "decision_options": [],
                    "confidence": 0.95
                }])
                .to_string())
            },
            |delivery| async {
                delivered.replace(Some(delivery));
                Ok(305)
            },
            || at,
        )
        .await;
    let sent = delivered.into_inner().unwrap();
    assert_eq!(sent.source, source());
    assert_eq!(sent.target.chat_id, 306);
    assert_eq!(sent.target.thread_id, None);
    assert!(runtime.turn_context("dispatch", &source(), at).is_empty());
}

#[test]
fn calendar_changes_include_moves_and_deletions_but_ignore_the_rolling_window() {
    use crate::calendar::{CalendarCache, Event};
    let spec = crate::config::schema::CalendarSpec {
        name: "Platform".into(),
        id: "platform.example".into(),
        agents: vec!["dispatch".into()],
        holidays: false,
    };
    let event = |id: &str, day| Event {
        id: Some(id.to_string()),
        start: format!("2032-04-{day:02}"),
        end: format!("2032-04-{:02}", day + 1),
        all_day: true,
        summary: format!("Quartz shuttle {id}"),
        location: None,
        day_off: false,
        creator: None,
    };
    let mut old = CalendarCache::empty(&spec);
    old.window_from = Some(local(0) - chrono::Days::new(4));
    old.window_to = Some(local(0) + chrono::Days::new(3));
    old.events = vec![
        event("old-window", 4),
        event("removed", 8),
        event("moved", 8),
    ];
    let new = vec![event("moved", 9), event("new-window", 11)];
    let changes = evidence::calendar_changes(
        &spec,
        &old,
        &new,
        local(0) - chrono::Days::new(3),
        local(0) + chrono::Days::new(4),
        local(11),
    );
    assert_eq!(changes.len(), 2);
    assert!(
        changes[0].text.contains("Updated calendar event")
            && changes[0].text.contains("previously")
    );
    assert!(changes[1].text.contains("Removed calendar event"));
    assert!(changes[0]
        .reference
        .id
        .contains(&crate::calendar::event_ref("moved")));
    assert!(changes[1]
        .reference
        .id
        .contains(&crate::calendar::event_ref("removed")));
}

#[tokio::test]
async fn an_invalid_model_reply_is_audited_without_sending() {
    let dir = tempfile::tempdir().unwrap();
    let audit = crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    open(&runtime, "question", local(9));
    runtime.observe(message(local(10))).unwrap();
    let at = local(11);
    runtime
        .sweep(
            SweepContext {
                reason: Trigger::Fixed(at),
                now: at,
                owner_dm: Some(306),
                audit: &audit,
            },
            None,
            |_| async { Ok("the serialization failed".into()) },
            |_| async { panic!("invalid judgment reached the sender") },
            || at,
        )
        .await;
    assert_eq!(runtime.snapshot().loops[0].last_checked_at, Some(at));
    assert!(std::fs::read_to_string(audit.raw_path_for(at))
        .unwrap()
        .contains("invalid_judgment"));
}

#[test]
fn configuration_uses_typed_defaults_and_accepts_partial_overrides() {
    let defaults: Settings = serde_yaml::from_str("{}").unwrap();
    assert!(!defaults.enabled);
    assert_eq!(defaults.confidence_threshold, 0.8);
    assert_eq!(defaults.daily_cap, 3);
    assert!(defaults.in_quiet_hours(local(23)));
    assert!(!defaults.in_quiet_hours(local(8)));
    let custom: Settings =
        serde_yaml::from_str("enabled: true\nsweep_times: ['10:45']\nloop_ttl_days: {claim: 12}")
            .unwrap();
    assert!(custom.enabled && custom.problems().is_empty());
    assert_eq!(custom.loop_ttl_days.claim, 12);
    assert_eq!(custom.loop_ttl_days.decision, 7);
}

#[test]
fn send_gate_rejects_old_evidence_expired_items_low_confidence_and_a_full_day() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    open(&runtime, "question", local(9));
    let mut item = runtime.snapshot().loops[0].clone();
    let settings = &runtime.settings;
    let now = local(11);
    let at_gate = |item: &OpenLoop, judged: &Judged, sent_today| {
        send_gate(item, judged, settings, now, false, sent_today, Some(306))
    };
    assert_eq!(
        at_gate(&item, &resolved(local(8)), 0),
        Err(Block::StaleEvidence)
    );
    let mut verdict = resolved(local(10));
    verdict.confidence = 0.79;
    assert_eq!(at_gate(&item, &verdict, 0), Err(Block::LowConfidence));
    verdict.confidence = 0.8;
    assert!(at_gate(&item, &verdict, 2).is_ok());
    assert_eq!(at_gate(&item, &verdict, 3), Err(Block::DailyCap));
    item.expires_at = now;
    assert_eq!(at_gate(&item, &verdict, 0), Err(Block::Expired));
}

#[tokio::test]
async fn a_failed_rejudgment_does_not_send_a_previous_quiet_hours_result() {
    let dir = tempfile::tempdir().unwrap();
    let audit = crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(20)).unwrap();
    open(&runtime, "question", local(20));
    runtime.observe(message(local(22))).unwrap();
    let sent = std::cell::RefCell::new(Vec::new());
    sweep(
        &runtime,
        local(23),
        "resolved",
        &Cell::new(0),
        &sent,
        &audit,
    )
    .await;
    assert!(sent.borrow().is_empty());

    let next_morning = local(9) + chrono::Days::new(1);
    let mut update = source();
    update.message_id += 2;
    runtime
        .observe(Change::telegram(
            &update,
            next_morning - chrono::TimeDelta::minutes(1),
            "The Quartz shuttle timetable has changed.",
            None,
        ))
        .unwrap();
    runtime
        .sweep(
            SweepContext {
                reason: Trigger::Fixed(next_morning),
                now: next_morning,
                owner_dm: Some(306),
                audit: &audit,
            },
            None,
            |_| async { Ok("incomplete JSON".into()) },
            |_| async { panic!("outdated quiet-hours result reached the sender") },
            || next_morning,
        )
        .await;
    assert!(runtime.snapshot().deferred.is_empty());
}

fn route_choice(at: DateTime<Utc>) -> Change {
    let mut from = source();
    from.message_id += 1;
    Change::telegram(
        &from,
        at,
        "《Quartz》 shuttle: River route or Hill route?",
        None,
    )
}

async fn decide(
    runtime: &Runtime,
    at: DateTime<Utc>,
    options: [&str; 2],
    during_judgment: impl Fn(),
    audit: &dyn AuditSink,
) -> Vec<Delivery> {
    let sent = std::cell::RefCell::new(Vec::new());
    runtime
        .sweep(
            SweepContext {
                reason: Trigger::Fixed(at),
                now: at,
                owner_dm: Some(306),
                audit,
            },
            None,
            |candidates| async move {
                during_judgment();
                Ok(serde_json::json!([{
                    "loop_id": candidates[0].item.id,
                    "verdict": "needs_decision",
                    "headline": "The Quartz shuttle runs two routes.",
                    "evidence": [candidates[0].changes[0].reference.id],
                    "decision_options": options,
                    "confidence": 0.95
                }])
                .to_string())
            },
            |delivery| async {
                sent.borrow_mut().push(delivery);
                Ok(302)
            },
            || at,
        )
        .await;
    sent.into_inner()
}

const ROUTES: [&str; 2] = ["River route", "Hill route"];

#[tokio::test]
async fn shared_words_without_a_matching_case_do_not_trigger_a_decision() {
    let dir = tempfile::tempdir().unwrap();
    let audit = crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    open(&runtime, "decision", local(9));
    let mut from = source();
    from.message_id += 1;
    runtime
        .observe(Change::telegram(
            &from,
            local(10),
            "《Birch》 shuttle route: River route or Hill route?",
            None,
        ))
        .unwrap();
    assert!(decide(
        &runtime,
        local(11),
        ROUTES,
        || panic!("unrelated case reached judge"),
        &audit
    )
    .await
    .is_empty());
    assert_eq!(runtime.snapshot().loops[0].status, Status::Open);
}

#[tokio::test]
async fn a_decision_requires_options_in_the_cited_change() {
    let dir = tempfile::tempdir().unwrap();
    let audit = crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    open(&runtime, "decision", local(9));
    runtime.observe(route_choice(local(10))).unwrap();
    assert!(decide(
        &runtime,
        local(11),
        ["River route", "Lake route"],
        || {},
        &audit
    )
    .await
    .is_empty());
    assert!(runtime.snapshot().receipts.is_empty());
    assert!(runtime.snapshot().deferred.is_empty());
}

fn short_answer(at: DateTime<Utc>) -> Change {
    let mut from = source();
    from.message_id += 2;
    Change::telegram(&from, at, "Already done.", None)
}

#[tokio::test]
async fn a_short_answer_while_judging_cancels_the_decision() {
    let dir = tempfile::tempdir().unwrap();
    let audit = crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    open(&runtime, "decision", local(9));
    runtime.observe(route_choice(local(10))).unwrap();
    let sent = decide(
        &runtime,
        local(11),
        ROUTES,
        || {
            runtime.observe(short_answer(local(11))).unwrap();
        },
        &audit,
    )
    .await;
    assert!(sent.is_empty());
    assert!(runtime.snapshot().receipts.is_empty());
}

#[tokio::test]
async fn a_later_answer_invalidates_a_quiet_hours_decision_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let audit = crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    open(&runtime, "decision", local(9));
    runtime.observe(route_choice(local(22))).unwrap();
    assert!(decide(&runtime, local(23), ROUTES, || {}, &audit)
        .await
        .is_empty());
    assert_eq!(runtime.snapshot().deferred.len(), 1);
    runtime.observe(short_answer(local(23))).unwrap();
    drop(runtime);
    let next = local(9) + chrono::Days::new(1);
    let runtime = Runtime::open(dir.path(), settings(), next).unwrap();
    assert!(decide(&runtime, next, ROUTES, || {}, &audit)
        .await
        .is_empty());
    assert!(runtime.snapshot().deferred.is_empty());
    assert!(runtime.snapshot().receipts.is_empty());
}

#[tokio::test]
async fn a_decision_is_posted_with_options_and_stays_open_for_the_owner() {
    let dir = tempfile::tempdir().unwrap();
    let audit = crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    open(&runtime, "decision", local(9));
    runtime.observe(route_choice(local(10))).unwrap();
    let sent = decide(&runtime, local(11), ROUTES, || {}, &audit).await;
    assert_eq!(sent.len(), 1);
    assert!(sent[0]
        .text
        .ends_with("要選哪個方案？\n1. River route\n2. Hill route"));
    assert_eq!(runtime.snapshot().loops[0].status, Status::Open);
    assert!(decide(
        &runtime,
        local(12),
        ROUTES,
        || panic!("already sent"),
        &audit
    )
    .await
    .is_empty());
}

#[tokio::test]
async fn a_fenced_json_reply_is_still_read() {
    let dir = tempfile::tempdir().unwrap();
    let audit = crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    open(&runtime, "question", local(9));
    runtime.observe(message(local(10))).unwrap();
    let at = local(11);
    let sent = std::cell::RefCell::new(Vec::new());
    runtime
        .sweep(
            SweepContext {
                reason: Trigger::Fixed(at),
                now: at,
                owner_dm: Some(306),
                audit: &audit,
            },
            None,
            |candidates| async move {
                let candidate: &Candidate = &candidates[0];
                let body = serde_json::json!([{
                    "loop_id": candidate.item.id,
                    "verdict": "resolved",
                    "headline": "The Quartz shuttle departs at 16:30.",
                    "evidence": [candidate.changes[0].reference.id],
                    "decision_options": [],
                    "confidence": 0.95
                }]);
                Ok(format!("```json\n{body:#}\n```"))
            },
            |delivery| {
                sent.borrow_mut().push(delivery);
                async { Ok(305) }
            },
            || at,
        )
        .await;
    assert_eq!(sent.borrow().len(), 1);
    assert_eq!(runtime.snapshot().loops[0].status, Status::Resolved);
}

#[test]
fn decisions_accept_direct_replies_but_not_another_case_or_reply_target() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    open(&runtime, "decision", local(9));
    let item = &runtime.snapshot().loops[0];
    let mut from = source();
    from.message_id += 1;
    let linked = |text, reply| Change::telegram(&from, local(10), text, reply).matches(item, None);
    let original = Some(item.source.message_id);
    assert!(linked(
        "Quartz shuttle: River route or Hill route?",
        original
    ));
    assert!(!linked("Quartz shuttle: River route or Hill route?", None));
    assert!(!linked("《Birch》 shuttle route: River or Hill?", original));
    assert!(!linked(
        "《Quartz》 shuttle route: River or Hill?",
        Some(50)
    ));
    assert!(!linked("《Quartz》 and 《Birch》 shuttle route", None));
    assert!(linked("《Quartz》 shuttle route", source().thread_id));
}

#[tokio::test]
async fn other_topic_activity_keeps_a_valid_deferred_decision() {
    let dir = tempfile::tempdir().unwrap();
    let audit = crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    open(&runtime, "decision", local(9));
    runtime.observe(route_choice(local(22))).unwrap();
    assert!(decide(&runtime, local(23), ROUTES, || {}, &audit)
        .await
        .is_empty());
    let mut other = source();
    other.thread_id = Some(719);
    other.message_id += 2;
    runtime
        .observe(Change::telegram(&other, local(23), "Done", None))
        .unwrap();
    drop(runtime);
    let next = local(9) + chrono::Days::new(1);
    let runtime = Runtime::open(dir.path(), settings(), next).unwrap();
    assert_eq!(
        decide(&runtime, next, ROUTES, || panic!("already judged"), &audit)
            .await
            .len(),
        1
    );
}

#[tokio::test]
async fn legacy_pending_decisions_without_a_current_message_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let audit = crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    let id = open(&runtime, "decision", local(9));
    runtime.observe(route_choice(local(22))).unwrap();
    assert!(decide(&runtime, local(23), ROUTES, || {}, &audit)
        .await
        .is_empty());
    let mut old = serde_json::to_value(runtime.snapshot()).unwrap();
    old["activity"][0]
        .as_object_mut()
        .unwrap()
        .remove("last_change_id");
    old["deferred"][&id]["evidence"][0]["scope"]["Telegram"]
        .as_object_mut()
        .unwrap()
        .remove("reply_to");
    std::fs::write(&runtime.path, serde_json::to_vec(&old).unwrap()).unwrap();
    drop(runtime);
    let next = local(9) + chrono::Days::new(1);
    let runtime = Runtime::open(dir.path(), settings(), next).unwrap();
    assert!(decide(&runtime, next, ROUTES, || {}, &audit)
        .await
        .is_empty());
    assert!(runtime.snapshot().deferred.is_empty());
}

#[test]
fn saved_verdicts_cannot_mix_options_or_repurpose_a_question() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    open(&runtime, "decision", local(9));
    let mut item = runtime.snapshot().loops.remove(0);
    let mut judged = resolved(local(10));
    judged.verdict = Verdict::NeedsDecision;
    judged.decision_options = ROUTES.map(String::from).to_vec();
    let gate = |item: &OpenLoop, judged: &Judged| {
        send_gate(
            item,
            judged,
            &runtime.settings,
            local(11),
            false,
            0,
            Some(306),
        )
    };
    // Simulate an old keyword-only match with options in the wrong case.
    judged.evidence[0].text = "《Birch》 shuttle route: River route or Hill route?".into();
    assert_eq!(gate(&item, &judged), Err(Block::StaleEvidence));
    judged.evidence = vec![route_choice(local(10)), route_choice(local(11))];
    assert_eq!(gate(&item, &judged), Err(Block::UnsupportedDecision));
    judged.evidence.pop();
    assert!(gate(&item, &judged).is_ok());
    item.kind = Kind::Question;
    assert_eq!(gate(&item, &judged), Err(Block::UnsupportedDecision));
}

#[tokio::test]
async fn unanchored_feedback_cannot_reopen_a_non_owner_choice() {
    let dir = tempfile::tempdir().unwrap();
    let audit = crate::audit::FileAuditWriter::new(dir.path().join("audit")).unwrap();
    let runtime = Runtime::open(dir.path(), settings(), local(9)).unwrap();
    let mut from = source();
    from.owner = false;
    from.role = "member".into();
    from.user_id = Some(401);
    let (_, markers) =
        extract_markers("[KAGE_LOOP: kind=decision, about=銀杏專案要選擇哪個封面方案？]");
    runtime
        .apply_turn("dispatch", &from, &markers, local(9))
        .unwrap();
    from.message_id += 1;
    let feedback = Change::telegram(
        &from,
        local(10),
        "楓葉專案的封面方案，左邊和右邊都不錯。",
        None,
    );
    assert!(crate::calendar::same_thing(
        &runtime.snapshot().loops[0].about,
        &feedback.text
    ));
    runtime.observe(feedback).unwrap();
    let sent = decide(
        &runtime,
        local(11),
        ["左邊", "右邊"],
        || panic!("feedback reached judge"),
        &audit,
    )
    .await;
    assert!(sent.is_empty());
}
