fn production(source: &str) -> String {
    let cutoff = ["#[cfg", "(test)]"].concat();
    source
        .split(&cutoff)
        .next()
        .unwrap()
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn interactive_reply_registers_the_shared_processors_markers() {
    let reply = production(include_str!("../src/bot/agent_reply.rs"));
    let pipeline = production(include_str!("../src/bot/pipeline.rs"));
    assert!(reply.contains(
        &[
            "let (text, loop_markers) = ",
            "crate::proactive::extract_markers(text)"
        ]
        .concat()
    ));
    assert!(pipeline.matches(&[".apply_turn(", "\n"].concat()).count() >= 2);
    assert!(pipeline.contains(&["&processed.", "loop_markers"].concat()));
    // Topic threads get the same open-loop list as ordinary replies.
    assert!(pipeline.contains(&["proactive.as_ref().map(|_| ", "&loop_source)"].concat()));
    let topic = production(include_str!("../src/bot/topic_dispatcher.rs"));
    assert!(topic.contains(&["runtime.turn_context(", "&synthetic.handle.name, source"].concat()));
    assert!(topic.contains(&["&format!(\"{proactive_hint}", "{own_state}{text}\")"].concat()));
}

#[test]
fn the_daemon_wires_evidence_and_scheduled_judgment() {
    let main = production(include_str!("../src/main.rs"));
    let telegram = production(include_str!("../src/bot/teloxide_runner.rs"));
    let calendar = production(include_str!("../src/calendar/mod.rs"));
    let scheduler = production(include_str!("../src/cron/scheduler.rs"));
    assert!(main.contains(&[".with_proactive(", "proactive)"].concat()));
    assert!(telegram.contains(&["crate::proactive::", "observe_telegram("].concat()));
    assert!(calendar.contains(&["crate::proactive::", "observe_calendar("].concat()));
    assert!(scheduler.contains(&["crate::judge::", "ask(kind, ask)"].concat()));
    assert!(scheduler.contains(&["crate::mail::", "fetch_proactive_changes("].concat()));
    assert!(scheduler.contains(&[".reply_", "once("].concat()));
    assert!(scheduler.contains(&["self.sweep_proactive_", "if_due(now).await"].concat()));
    assert!(scheduler.contains(&["schedule.runtime.", "sweep("].concat()));
    assert!(
        scheduler.contains(&["|candidates| scheduler.", "judge_proactive(candidates)"].concat())
    );
    let outbound = production(include_str!("../src/bot/outbound.rs"));
    assert!(outbound.contains(&[".reply_to_", "message_id("].concat()));
    assert!(outbound.contains(&["\"chat_id\": ", "source_chat_id"].concat()));
    let reply = outbound
        .split_once(&["async fn ", "reply_once("].concat())
        .unwrap()
        .1;
    assert!(reply.contains(
        &[
            "let body = ",
            "external_reply_body(chat_id, thread_id, source_chat_id, source_message_id, &text)"
        ]
        .concat()
    ));
    assert!(reply.contains(&[".json(", "&body)"].concat()));
}
