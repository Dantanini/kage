//! Mid-turn delivery for scheduled turns.
//!
//! A scheduled turn used to speak once, when it ended. A long turn that had
//! finished its first piece of work twenty minutes in still delivered nothing
//! until the very end, and a turn that died halfway lost what it had done.
//!
//! The trigger is explicit and already familiar: the model writes a piece,
//! then a line holding only `[KAGE_SPLIT]` (the marker interactive turns use
//! to cut messages), then goes on working. The text up to that marker is
//! handed to the scheduler right away; whatever follows the last marker is
//! the turn's ordinary reply and goes out when the turn ends, as before. A
//! turn that never writes the marker behaves exactly as it did.
//!
//! This module owns the two vendor-neutral pieces: the task-local outlet the
//! scheduler installs around a turn, and [`MidwayScanner`], a pure state
//! machine over claude's stream-json lines. Which vendors can feed it is
//! `Vendor::midway_send`.

use std::sync::{Arc, Mutex};

use tokio::sync::mpsc::UnboundedSender;

use crate::bot::partial_output::{Pipe, Tee};
use crate::bot::tg_sender::split_break_head;

tokio::task_local! {
    /// Where finished mid-turn segments go. Installed by the scheduler around
    /// one scheduled turn; absent for every interactive turn.
    static OUTLET: UnboundedSender<Segment>;
}

/// One mid-turn segment: its position in the turn (0, 1, 2 …) and its text.
/// The position, not the text, tells a retry's replay from a new segment.
pub type Segment = (usize, String);

/// Run `fut` with `outlet` installed as the current mid-turn outlet.
pub async fn with_outlet<F: std::future::Future>(outlet: UnboundedSender<Segment>, fut: F) -> F::Output {
    OUTLET.scope(outlet, fut).await
}

/// The outlet of the scheduled turn running in this task, if any.
pub fn current_outlet() -> Option<UnboundedSender<Segment>> {
    OUTLET.try_with(|o| o.clone()).ok()
}

/// Run one scheduled turn, handing every mid-turn segment to `deliver` in
/// order while the turn is still going. Returns the turn's own result, the
/// segments that were delivered, and the ones held back for the end of the turn.
///
/// Delivery runs beside the turn, never in front of it: a slow delivery (an
/// HTML conversion, a hung send) must not pause the turn's own timeout and
/// stop monitoring, so both are polled together. Every segment is still
/// handed over before this returns, in order.
///
/// A segment for which `defer` is true (it carries a marker only the end of
/// the turn can act on, such as a question for another agent) is not
/// delivered; it comes back in the third list so the caller can fold it into
/// the final reply.
///
/// Which segments are new is decided by position and text: the dispatcher
/// retries a turn once on a transient failure and the replay starts counting
/// from 0 again, so a position already handled with the same text (ignoring
/// surrounding whitespace) is skipped. A new session may write something else
/// at the same position; that is new and is sent. Equal text at a new
/// position is a new segment (two jobs may both answer "done").
pub async fn run_with_midway<T, D, F, Fut>(
    turn: impl std::future::Future<Output = T>,
    defer: D,
    mut deliver: F,
) -> (T, Vec<String>, Vec<String>)
where
    D: Fn(&str) -> bool,
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Segment>();
    let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
    let turn = async move {
        let out = with_outlet(tx, turn).await;
        let _ = done_tx.send(());
        out
    };
    let pump = async {
        let mut sent: Vec<String> = Vec::new();
        let mut deferred: Vec<String> = Vec::new();
        // Text handled at each position. A retry replays from position 0; a
        // position counts as a replay only when its text is the same too.
        let mut handled: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
        let mut finishing = false;
        loop {
            let (pos, seg) = if finishing {
                match rx.try_recv() {
                    Ok(s) => s,
                    Err(_) => break,
                }
            } else {
                tokio::select! {
                    biased;
                    Some(s) = rx.recv() => s,
                    _ = &mut done_rx => { finishing = true; continue; }
                }
            };
            if handled.get(&pos).is_some_and(|h| h == seg.trim()) {
                continue;
            }
            handled.insert(pos, seg.trim().to_string());
            if defer(&seg) {
                deferred.push(seg);
            } else {
                sent.push(seg.clone());
                deliver(seg).await;
            }
        }
        (sent, deferred)
    };
    let (out, (sent, deferred)) = tokio::join!(turn, pump);
    (out, sent, deferred)
}

/// Usage line appended to the cron task instruction, only for a dispatcher
/// that can actually post pieces mid-turn (`Vendor::midway_send`). `None`
/// (kind unknown) and every not-applicable kind get no line: promising an
/// immediate send the vendor cannot make would just print the marker later.
pub fn prompt_hint(kind: Option<crate::config::DispatcherKind>) -> &'static str {
    use crate::bot::vendor::{MidwaySend, Vendor};
    match kind.map(Vendor::midway_send) {
        Some(MidwaySend::Supported { .. }) => PROMPT_HINT,
        Some(MidwaySend::NotApplicable(_)) | None => "",
    }
}

/// What the model is told so it can use the mid-turn send.
pub const PROMPT_HINT: &str = "長任務可以做完一件就先送一件：寫完那件的訊息，接著單獨一行 [KAGE_SPLIT]，再繼續做下一件；\
含該行的這則訊息會立刻送出（可帶 [KAGE_SEND_FILE]；要問別的 agent 的 [KAGE_ASK] 不會中途送，留到回合結束），回合最後一則訊息照舊在回合結束時送出。";

/// What to send of `text` before a tool call, if anything: the whole message
/// when it holds a split marker with content in front of it, else `None`.
/// Text after the last marker rides along — the final reply is only the turn's
/// last message, so anything left behind here would never be posted.
pub fn segment_to_send(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let last = lines.iter().rposition(|l| split_break_head(l).is_some())?;
    // A marker with nothing in front of it is not a segment.
    let has_content = lines[..=last]
        .iter()
        .any(|l| !split_break_head(l).unwrap_or(l).trim().is_empty());
    has_content.then(|| text.trim_end().to_string())
}

/// Reads claude stream-json lines and yields the segments that are safe to
/// send mid-turn.
///
/// An assistant text line may be the turn's last message or just the lead-in
/// to a tool call, and the line itself does not say which. So text is held
/// until the next line decides it: a tool call or a tool result means the turn
/// went on (the held text is a mid-turn message — scan it); the `result` line
/// means it was the final reply (drop it — the end-of-turn send owns it).
#[derive(Debug, Default)]
pub struct MidwayScanner {
    held: String,
}

impl MidwayScanner {
    /// Feed one complete stdout line; returns a segment to send now, if any.
    pub fn feed(&mut self, line: &str) -> Option<String> {
        let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
        match v.get("type").and_then(|t| t.as_str())? {
            "assistant" => {
                // A subagent's messages are not this turn's reply.
                if v.get("parent_tool_use_id").is_some_and(|p| !p.is_null()) {
                    return None;
                }
                let blocks = v.pointer("/message/content").and_then(|c| c.as_array())?;
                let mut released = None;
                for b in blocks {
                    match b.get("type").and_then(|t| t.as_str()) {
                        Some("text") => {
                            if let Some(t) = b.get("text").and_then(|t| t.as_str()) {
                                if !self.held.is_empty() {
                                    self.held.push('\n');
                                }
                                self.held.push_str(t);
                            }
                        }
                        Some("tool_use") => released = released.or_else(|| self.release()),
                        _ => {}
                    }
                }
                released
            }
            "user" => self.release(),
            "result" => {
                self.held.clear();
                None
            }
            _ => None,
        }
    }

    fn release(&mut self) -> Option<String> {
        let text = std::mem::take(&mut self.held);
        segment_to_send(&text)
    }
}

/// Tee that scans claude's stdout and pushes mid-turn segments into `outlet`.
pub fn claude_midway_tee(outlet: UnboundedSender<Segment>) -> Tee {
    let state = Mutex::new((Vec::<u8>::new(), MidwayScanner::default(), 0usize));
    Arc::new(move |pipe, bytes| {
        if pipe != Pipe::Out {
            return;
        }
        let Ok(mut guard) = state.lock() else { return };
        let (buf, scanner, count) = &mut *guard;
        buf.extend_from_slice(bytes);
        while let Some(i) = buf.iter().position(|&c| c == b'\n') {
            let line: Vec<u8> = buf.drain(..=i).collect();
            if let Some(seg) = scanner.feed(&String::from_utf8_lossy(&line)) {
                let _ = outlet.send((*count, seg));
                *count += 1;
            }
        }
    })
}

/// Fan one chunk out to two tees (the partial log and the midway scanner).
pub fn both(a: Option<Tee>, b: Tee) -> Tee {
    match a {
        None => b,
        Some(a) => Arc::new(move |pipe, bytes| {
            a(pipe, bytes);
            b(pipe, bytes);
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_segment_sent_as_the_turn_ends_is_still_delivered() {
        let got = Arc::new(Mutex::new(Vec::<String>::new()));
        let g = got.clone();
        let (out, sent, _) = run_with_midway(
            async {
                current_outlet().unwrap().send((0, "x".into())).unwrap();
                42
            },
            |_: &str| false,
            move |seg| {
                let g = g.clone();
                async move { g.lock().unwrap().push(seg) }
            },
        )
        .await;
        assert_eq!(out, 42);
        assert_eq!(sent, vec!["x".to_string()]);
        assert_eq!(*got.lock().unwrap(), vec!["x".to_string()], "回合一結束就送出的段不能被丟掉");
    }

    #[test]
    fn the_hint_is_given_only_to_vendors_that_can_send_midway() {
        use crate::bot::vendor::{MidwaySend, Vendor};
        for kind in crate::config::DispatcherKind::ALL {
            let hint = prompt_hint(Some(*kind));
            match Vendor::midway_send(*kind) {
                MidwaySend::Supported { .. } => {
                    assert!(hint.contains("[KAGE_SPLIT]") && hint.contains("[KAGE_SEND_FILE]"), "{kind:?}");
                }
                MidwaySend::NotApplicable(_) => assert!(hint.is_empty(), "{kind:?} 不能中途送卻被告知可以"),
            }
        }
        assert!(prompt_hint(None).is_empty(), "不知道廠商就不承諾");
    }

    fn text_line(t: &str) -> String {
        serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":t}]}}).to_string()
    }
    fn tool_line() -> String {
        serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{}}]}}).to_string()
    }
    fn tool_result_line() -> String {
        serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}).to_string()
    }
    fn result_line(t: &str) -> String {
        serde_json::json!({"type":"result","result":t}).to_string()
    }

    #[test]
    fn a_segment_before_a_tool_call_is_released_when_the_tool_call_arrives() {
        let mut s = MidwayScanner::default();
        assert_eq!(s.feed(&text_line("段1\n[KAGE_SPLIT]")), None, "還不知道是不是最後一則");
        assert_eq!(s.feed(&tool_line()).as_deref(), Some("段1\n[KAGE_SPLIT]"));
        assert_eq!(s.feed(&tool_result_line()), None);
        assert_eq!(s.feed(&text_line("段2")), None);
        assert_eq!(s.feed(&result_line("段2")), None, "最後一則留給回合末");
    }

    #[test]
    fn a_tool_result_alone_also_releases_the_held_segment() {
        let mut s = MidwayScanner::default();
        assert_eq!(s.feed(&text_line("段1\n[KAGE_SPLIT]")), None);
        assert_eq!(s.feed(&tool_result_line()).as_deref(), Some("段1\n[KAGE_SPLIT]"));
        assert_eq!(s.feed(&tool_result_line()), None, "暫存已清空");
    }

    #[test]
    fn the_final_message_is_never_released_even_with_a_marker() {
        let mut s = MidwayScanner::default();
        assert_eq!(s.feed(&text_line("甲\n[KAGE_SPLIT]\n乙")), None);
        assert_eq!(s.feed(&result_line("甲\n[KAGE_SPLIT]\n乙")), None);
        assert_eq!(s.feed(&tool_line()), None, "result 之後暫存已清空");
    }

    #[test]
    fn narration_without_a_marker_is_not_released() {
        let mut s = MidwayScanner::default();
        s.feed(&text_line("我先查一下"));
        assert_eq!(s.feed(&tool_line()), None);
    }

    #[test]
    fn the_whole_message_goes_out_including_text_after_the_last_marker() {
        assert_eq!(
            segment_to_send("甲\n[KAGE_SPLIT]\n乙\n[KAGE_SPLIT]\n接著查").as_deref(),
            Some("甲\n[KAGE_SPLIT]\n乙\n[KAGE_SPLIT]\n接著查")
        );
        assert_eq!(segment_to_send("沒有標記"), None);
        assert_eq!(segment_to_send("[KAGE_SPLIT]\n後面"), None);
        assert_eq!(segment_to_send("說明 `[KAGE_SPLIT]` 的用法"), None);
    }

    #[test]
    fn text_after_the_marker_in_a_message_that_goes_on_to_a_tool_is_kept() {
        let mut s = MidwayScanner::default();
        assert_eq!(s.feed(&text_line("甲\n[KAGE_SPLIT]\n接著做乙")), None);
        assert_eq!(s.feed(&tool_line()).as_deref(), Some("甲\n[KAGE_SPLIT]\n接著做乙"), "切點後的字不能丟");
    }

    #[test]
    fn the_tee_numbers_segments_in_order() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let tee = claude_midway_tee(tx);
        let all = format!(
            "{}\n{}\n{}\n{}\n",
            text_line("甲\n[KAGE_SPLIT]"), tool_line(), text_line("甲\n[KAGE_SPLIT]"), tool_line()
        );
        tee(Pipe::Out, all.as_bytes());
        assert_eq!(rx.try_recv(), Ok((0, "甲\n[KAGE_SPLIT]".to_string())));
        assert_eq!(rx.try_recv(), Ok((1, "甲\n[KAGE_SPLIT]".to_string())));
    }

    async fn run_segments(segs: &[(usize, &str)], defer_marker: Option<&'static str>) -> (Vec<String>, Vec<String>) {
        let got = Arc::new(Mutex::new(Vec::<String>::new()));
        let g = got.clone();
        let owned: Vec<(usize, String)> = segs.iter().map(|(p, t)| (*p, t.to_string())).collect();
        let (_, sent, deferred) = run_with_midway(
            async move {
                let o = current_outlet().unwrap();
                for s in owned {
                    o.send(s).unwrap();
                }
            },
            move |t: &str| defer_marker.is_some_and(|m| t.contains(m)),
            move |seg| {
                let g = g.clone();
                async move { g.lock().unwrap().push(seg) }
            },
        )
        .await;
        assert_eq!(*got.lock().unwrap(), sent);
        (sent, deferred)
    }

    #[tokio::test]
    async fn the_same_text_at_two_positions_is_two_segments() {
        let (sent, _) = run_segments(&[(0, "完成"), (1, "完成")], None).await;
        assert_eq!(sent, vec!["完成".to_string(), "完成".to_string()], "兩項工作都回「完成」不能被吞");
    }

    #[tokio::test]
    async fn a_retry_replaying_earlier_positions_is_not_sent_twice() {
        let (sent, _) = run_segments(&[(0, "a"), (1, "b"), (0, "a"), (1, "b"), (2, "c")], None).await;
        assert_eq!(sent, vec!["a".to_string(), "b".to_string(), "c".to_string()]);
    }

    #[tokio::test]
    async fn a_retry_writing_different_text_at_a_handled_position_is_sent() {
        let (sent, _) = run_segments(&[(0, "a"), (0, "a2"), (0, " a2\n"), (1, "b")], None).await;
        assert_eq!(sent, vec!["a".to_string(), "a2".to_string(), "b".to_string()], "同順位內容不同照送；只差空白算重送");
    }

    #[tokio::test]
    async fn a_segment_the_caller_defers_is_returned_not_delivered() {
        let (sent, deferred) = run_segments(&[(0, "甲"), (1, "乙 ASK 丙")], Some("ASK")).await;
        assert_eq!(sent, vec!["甲".to_string()]);
        assert_eq!(deferred, vec!["乙 ASK 丙".to_string()]);
    }

    #[tokio::test]
    async fn a_slow_delivery_does_not_pause_the_turn() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let turn_done = Arc::new(AtomicBool::new(false));
        let seen_done = Arc::new(AtomicBool::new(false));
        let (td, sd) = (turn_done.clone(), seen_done.clone());
        let (_, sent, _) = run_with_midway(
            async move {
                current_outlet().unwrap().send((0, "x".into())).unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                td.store(true, Ordering::SeqCst);
            },
            |_: &str| false,
            move |_seg| {
                let (td, sd) = (turn_done.clone(), sd.clone());
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    sd.store(td.load(Ordering::SeqCst), Ordering::SeqCst);
                }
            },
        )
        .await;
        assert_eq!(sent.len(), 1);
        assert!(seen_done.load(Ordering::SeqCst), "送出還在等的時候，回合自己的計時與監控必須照跑");
    }

    #[test]
    fn a_subagent_message_is_ignored() {
        let mut s = MidwayScanner::default();
        let sub = serde_json::json!({"type":"assistant","parent_tool_use_id":"x","message":{"content":[{"type":"text","text":"旁\n[KAGE_SPLIT]"}]}}).to_string();
        s.feed(&sub);
        assert_eq!(s.feed(&tool_line()), None);
    }

    #[test]
    fn the_tee_reassembles_lines_split_across_chunks() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let tee = claude_midway_tee(tx);
        let all = format!("{}\n{}\n", text_line("段1\n[KAGE_SPLIT]"), tool_line());
        let (a, b) = all.as_bytes().split_at(17);
        tee(Pipe::Out, a);
        tee(Pipe::Err, b"noise\n");
        tee(Pipe::Out, b);
        assert_eq!(rx.try_recv(), Ok((0, "段1\n[KAGE_SPLIT]".to_string())));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn the_outlet_is_visible_only_inside_its_scope() {
        assert!(current_outlet().is_none());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        with_outlet(tx, async {
            current_outlet().expect("installed").send((0, "x".into())).unwrap();
        })
        .await;
        assert_eq!(rx.recv().await, Some((0, "x".to_string())));
        assert!(current_outlet().is_none());
    }
}
