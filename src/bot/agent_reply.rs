
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::bot::self_schedule::{ScheduleReject, SelfScheduleRequest};

/// An agent reply with every control marker taken out and acted on.
#[derive(Debug, Default, Clone)]
pub struct ProcessedReply {
    /// What the user should see. Still carries `[KAGE_SPLIT]` — the sender
    /// decides where messages break.
    pub text: String,
    /// Stray words already removed from this text before delivery.
    pub(crate) stray_removed: usize,
    /// Files to send: the ones the agent asked for with `[KAGE_SEND_FILE:…]`,
    /// followed by any it merely *mentioned* inside its own repo.
    pub attachments: Vec<PathBuf>,
    /// Notes the agent asked to keep (`[KAGE_REMEMBER:…]`).
    pub remembered: Vec<String>,
    /// Follow-up turns the agent booked (`[KAGE_SCHEDULE:…]`).
    pub scheduled: Vec<SelfScheduleRequest>,
    /// Bookings that were refused, with the reason.
    pub schedule_rejects: Vec<ScheduleReject>,
    /// 「對這個人怎麼回答」的一句話（`[KAGE_PERSON_NOTE:…]`）。只有互動回合知道
    /// 這一輪是誰在問，所以只有那條路會記下來；其他路徑只負責不讓 marker 上螢幕。
    pub person_notes: Vec<crate::bot::person_notes::PersonNoteRequest>,
    pub(crate) loop_markers: crate::proactive::Markers,
}

/// Appended when a `[KAGE_MERGE]` line is taken off a reply on a path with
/// nobody present to press the card.
pub const MERGE_NOT_REQUESTED_NOTICE: &str =
    "（⚠ 合併請求沒能提出：這種回合沒有確認鈕。請在 owner 當場在問的回合再提一次，或直接回報 owner）";

/// Appended when a `[KAGE_JOB]` marker is dropped here.
pub const JOB_NOT_PROPOSED_NOTICE: &str =
    "（⚠ 定期任務提議沒能提出：這種回合沒有確認鈕。要設定的話，請在 agent 的話題裡直接說一次）";

/// Strip and collect every `[KAGE_*]` marker from `text`.
///
/// `already_pending` is the number of bookings the agent already has, used to
/// enforce the self-schedule cap. Callers without access to the cron store pass
/// 0 and the cap is applied where the real count is known.
///
/// `repo` is the agent's own directory. When given, any file the reply *names*
/// inside it is attached as well — see [`crate::bot::mentioned_files`] for why
/// that is not left to the reviewer to notice. Pass `None` where there is no
/// single owning agent, or where attachments are deliberately dropped.
pub fn process(
    text: &str,
    now: DateTime<Utc>,
    already_pending: usize,
    repo: Option<&Path>,
) -> ProcessedReply {
    let (text, loop_markers) = crate::proactive::extract_markers(text);
    let (text, mut attachments) = crate::bot::pipeline::extract_send_file_markers(&text);
    let (text, remembered) = crate::bot::pipeline::extract_remember_markers(&text);
    let (text, scheduled, mut schedule_rejects) =
        crate::bot::self_schedule::extract_schedule_markers(&text, now, already_pending);
    let (scheduled, link_rejects) =
        crate::bot::self_schedule::resolve_links(scheduled, crate::calendar::link_for_code);
    schedule_rejects.extend(link_rejects);
    // `[KAGE_CAL]` is answered by a second round only on the interactive path
    // (pipeline). Anywhere else — cron — there is no second round, so the
    // marker must not reach the chat as raw syntax. The cron prompt already
    // carries the full 14-day calendar.
    let (text, cal_queries, cal_rejects) = crate::calendar::extract_cal_markers(&text);
    if !cal_queries.is_empty() || !cal_rejects.is_empty() {
        tracing::warn!(
            target: "kage::calendar",
            queries = cal_queries.len(),
            "[KAGE_CAL] in a turn without a second round — stripped, not executed"
        );
    }
    // `[KAGE_CAL_ADD]` needs a confirm button under a live reply — only the
    // interactive path has one. Elsewhere it must not leak as syntax.
    let (text, cal_adds, add_rejects) =
        crate::calendar::extract_add_markers(&text, &crate::cron::taipei_offset());
    if !cal_adds.is_empty() || !add_rejects.is_empty() {
        tracing::warn!(
            target: "kage::calendar",
            adds = cal_adds.len(),
            "[KAGE_CAL_ADD] in a turn with no confirm button — stripped, not proposed"
        );
    }
    // Same for deletions: no button here, so nothing is deleted or shown.
    let (text, cal_dels, del_rejects) = crate::calendar::extract_del_markers(&text);
    if !cal_dels.is_empty() || !del_rejects.is_empty() {
        tracing::warn!(
            target: "kage::calendar",
            deletions = cal_dels.len(),
            "[KAGE_CAL_DEL] in a turn with no confirm button — stripped, not proposed"
        );
    }
    // And edits.
    let (text, cal_edits, edit_rejects) = crate::calendar::extract_edit_markers(&text);
    if !cal_edits.is_empty() || !edit_rejects.is_empty() {
        tracing::warn!(
            target: "kage::calendar",
            edits = cal_edits.len(),
            "[KAGE_CAL_EDIT] in a turn with no confirm button — stripped, not proposed"
        );
    }

    // Mail markers are answered only in a live turn the owner is asking the
    // main agent in (`mail::ask`). This path is never that turn, so they are
    // taken off, nothing is read, and the reader is told.
    let (text, mail_dropped) = crate::mail::ask::strip_markers(&text);
    if mail_dropped {
        tracing::warn!(target: "kage::mail", "mail marker in a turn mail is not handed to — stripped, not run");
    }

    // `[KAGE_JOB: …]` is a proposal someone has to confirm on the spot. This
    // path has nobody to press anything — the interactive pipeline takes the
    // marker out before it gets here — so it is stripped, nothing is kept,
    // and the reader is told why nothing was proposed.
    let (text, job_bodies, job_rejects) = crate::bot::job_proposal::extract_markers(&text);
    let job_dropped = !job_bodies.is_empty() || !job_rejects.is_empty();
    if job_dropped {
        tracing::warn!(
            target: "kage::job_proposal",
            proposals = job_bodies.len(),
            "[KAGE_JOB] in a turn with nobody to confirm — stripped, not proposed"
        );
    }

    // `[KAGE_STEPS: file=…]` starts a card under a live reply. The interactive
    // pipeline takes it out before it gets here; on any other path there is
    // no reply to post the card under, so it is stripped and the reader told.
    let (text, step_files, step_rejects) = crate::bot::step_cards::extract_markers(&text);
    let steps_dropped = !step_files.is_empty() || !step_rejects.is_empty();
    if steps_dropped {
        tracing::warn!(
            target: "kage::step_cards",
            "[KAGE_STEPS] in a turn that cannot post a card — stripped, not started"
        );
    }

    // `[KAGE_MERGE: …]` needs the owner to press a card under the reply. The
    // interactive pipeline takes the marker out before it gets here; on this
    // path it is stripped, nothing is looked up or kept, and the reader is
    // told.
    let (text, merge_asks, merge_rejects) = crate::bot::merge_request::extract_markers(&text);
    let merge_dropped = !merge_asks.is_empty() || !merge_rejects.is_empty();
    if merge_dropped {
        tracing::warn!(
            target: "kage::merge_request",
            requests = merge_asks.len(),
            "[KAGE_MERGE] in a turn with nobody to confirm — stripped, not requested"
        );
    }

    let (text, person_notes) = crate::bot::person_notes::extract_markers(&text);

    let mut text = crate::cron::quiet::strip_marker(&text);
    let stray_removed = repo.map_or(0, |repo| {
        super::stray_tokens::StrayTokens::load(repo).strip_in_place(&mut text)
    });

    // After the markers are stripped, so an explicit [KAGE_SEND_FILE:…] line is
    // not also re-detected as prose. Compared canonically because the marker
    // may be relative and the detector always returns a real path.
    if let Some(repo) = repo {
        let explicit: Vec<PathBuf> = attachments
            .iter()
            .filter_map(|a| {
                if a.is_absolute() {
                    a.canonicalize().ok()
                } else {
                    repo.join(a).canonicalize().ok()
                }
            })
            .collect();
        let reports = crate::bot::mentioned_files::reports_root_for(repo);
        let mut roots: Vec<&std::path::Path> = vec![repo];
        if let Some(r) = reports.as_deref() {
            roots.push(r);
        }
        for found in crate::bot::mentioned_files::mentioned_in(&text, &roots) {
            if !explicit.contains(&found) {
                attachments.push(found);
            }
        }
    }

    if job_dropped {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(JOB_NOT_PROPOSED_NOTICE);
    }
    if merge_dropped {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(MERGE_NOT_REQUESTED_NOTICE);
    }
    if mail_dropped {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(crate::mail::ask::NOT_ALLOWED_NOTICE);
    }
    if steps_dropped {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(crate::bot::step_cards::NOT_STARTED_NOTICE);
    }

    ProcessedReply {
        text,
        stray_removed,
        attachments,
        remembered,
        scheduled,
        schedule_rejects,
        person_notes,
        loop_markers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stray_tokens_are_removed_from_final_replies_using_the_repo_list() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Some(dir.path());
        let now = Utc::now();
        let raw = "Count 查。count 回。\n```text\ncount 程式碼\n```";
        assert_eq!(process(raw, now, 0, repo).text, raw);
        std::fs::create_dir(dir.path().join("memory")).unwrap();
        std::fs::write(dir.path().join("memory/stray-words.txt"), "strip: count\n").unwrap();
        assert_eq!(process(raw, now, 0, repo).text, "查。回。\n```text\ncount 程式碼\n```");
        assert_eq!(process(raw, now, 0, None).text, raw);
    }

    fn at() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-08-24T04:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn a_mail_marker_outside_a_live_turn_is_taken_off_and_the_reader_is_told() {
        let p = process("查到了。\n[KAGE_MAIL: from:shop]\n[KAGE_MAIL_READ: #abcdef1]", at(), 0, None);
        assert!(!p.text.contains("[KAGE_MAIL"), "{}", p.text);
        assert!(p.text.starts_with("查到了。") && p.text.ends_with(crate::mail::ask::NOT_ALLOWED_NOTICE), "{}", p.text);
        let plain = process("沒有標記。", at(), 0, None);
        assert!(!plain.text.contains(crate::mail::ask::NOT_ALLOWED_NOTICE), "{}", plain.text);
    }

    #[test]
    fn every_marker_is_taken_out_in_one_pass() {
        let raw = "先講結論。\n\
                   [KAGE_SEND_FILE:/tmp/a.md]\n\
                   中間這句要留著。\n\
                   [KAGE_REMEMBER: 記一筆]\n\
                   [KAGE_SCHEDULE: in=15m, do=看一下結果]\n\
                   [KAGE_STEPS: file=steps/demo.yaml]\n\
                   最後一句。";
        let p = process(raw, at(), 0, None);
        assert!(!p.text.contains("[KAGE_"), "markers still on screen: {}", p.text);
        assert!(p.text.contains("中間這句要留著"));
        assert!(p.text.contains("最後一句"));
        assert_eq!(p.attachments.len(), 1);
        assert_eq!(p.remembered.len(), 1);
        assert_eq!(p.scheduled.len(), 1);
    }

    #[test]
    fn a_job_marker_here_is_stripped_and_explained_and_never_kept() {
        let raw = "好的。\n[KAGE_JOB: 每天早上提醒我喝水]\n結尾。";
        let p = process(raw, at(), 0, None);
        assert!(!p.text.contains("KAGE_JOB"), "{}", p.text);
        assert!(p.text.contains("好的。") && p.text.contains("結尾。"));
        assert!(p.text.ends_with(JOB_NOT_PROPOSED_NOTICE), "{}", p.text);
        let plain = process("好的。", at(), 0, None);
        assert!(!plain.text.contains("定期任務提議"), "no marker, no notice");
    }

    #[test]
    fn a_merge_marker_here_is_stripped_and_explained() {
        let raw = "PR 準備好了。\n[KAGE_MERGE: pr=12, repo=example/project]\n結尾。";
        let p = process(raw, at(), 0, None);
        assert!(!p.text.contains("KAGE_MERGE"), "{}", p.text);
        assert!(p.text.contains("PR 準備好了。") && p.text.contains("結尾。"));
        assert!(p.text.ends_with(MERGE_NOT_REQUESTED_NOTICE), "{}", p.text);
        let plain = process("好的。", at(), 0, None);
        assert!(!plain.text.contains("合併請求"), "no marker, no notice");
    }

    #[test]
    fn a_person_note_marker_is_taken_out_and_handed_to_the_caller() {
        let raw = "好，之後講短一點。\n[KAGE_PERSON_NOTE: 回答三句以內]\n[KAGE_PERSON_NOTE: role=sky, 多用比喻]";
        let p = process(raw, at(), 0, None);
        assert_eq!(p.text, "好，之後講短一點。");
        let got: Vec<(Option<&str>, &str)> = p
            .person_notes
            .iter()
            .map(|r| (r.role.as_deref(), r.note.as_str()))
            .collect();
        assert_eq!(got, vec![(None, "回答三句以內"), (Some("sky"), "多用比喻")]);
    }

    /// The sender owns where messages break, so this must not touch it.
    /// Stripping it here would deliver a marked reply as one long block.
    #[test]
    fn the_split_marker_survives_for_the_sender() {
        let p = process("上半\n[KAGE_SPLIT]\n下半", at(), 0, None);
        assert!(
            p.text.contains(crate::bot::tg_sender::SPLIT_MARKER),
            "got: {}",
            p.text
        );
    }

    #[test]
    fn a_reply_with_no_markers_comes_back_unchanged() {
        let raw = "就是一段普通的回覆，沒有任何標記。";
        let p = process(raw, at(), 0, None);
        assert_eq!(p.text, raw);
        assert!(p.attachments.is_empty() && p.remembered.is_empty());
    }

    #[test]
    fn the_quiet_marker_never_reaches_the_screen() {
        let p = process("[KAGE_QUIET]\n", at(), 0, None);
        assert!(!p.text.contains("[KAGE_QUIET]"), "got: {}", p.text);
        assert!(crate::cron::quiet::is_quiet(&p.text));
        let p = process("有事要說\n[KAGE_QUIET]", at(), 0, None);
        assert!(!p.text.contains("[KAGE_QUIET]") && p.text.contains("有事要說"));
    }

    /// A marker mentioned inside a sentence is content, not control.
    #[test]
    fn a_marker_named_mid_sentence_is_left_alone() {
        let raw = "你可以用 [KAGE_REMEMBER: …] 這個語法叫我記東西。";
        let p = process(raw, at(), 0, None);
        assert!(p.text.contains("[KAGE_REMEMBER"), "got: {}", p.text);
        assert!(p.remembered.is_empty());
    }

    #[test]
    fn wiring_only_one_marker_is_the_failure_this_exists_to_prevent() {
        let raw = "[KAGE_SCHEDULE: in=5m, do=x]\n[KAGE_SEND_FILE:/tmp/b.md]\n本文";
        let p = process(raw, at(), 0, None);
        assert!(
            !p.text.contains("[KAGE_SEND_FILE"),
            "attachment markers must not appear in the message: {}",
            p.text
        );
        assert_eq!(p.attachments.len(), 1, "…and the file has to actually go");
    }

    /// The whole point of the `repo` argument: a reply that only *names* the
    /// file now carries it.
    #[test]
    fn a_named_file_inside_the_repo_is_attached_without_a_marker() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        std::fs::write(d.path().join("memory/brief.md"), "真正的答案").unwrap();

        let bare = process("已經整理進 memory/brief.md 了", at(), 0, None);
        assert!(bare.attachments.is_empty(), "no repo → unchanged behaviour");

        let p = process("已經整理進 memory/brief.md 了", at(), 0, Some(d.path()));
        assert_eq!(p.attachments.len(), 1, "this is the reply he keeps getting alone");
        assert!(p.text.contains("已經整理進"), "the text must not be rewritten");
    }

    /// An explicit marker and a prose mention of the same file is one upload.
    #[test]
    fn the_marker_and_a_mention_of_the_same_file_do_not_double_send() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("report.md"), "x").unwrap();
        let raw = "報告見 report.md\n[KAGE_SEND_FILE:report.md]";
        let p = process(raw, at(), 0, Some(d.path()));
        assert_eq!(p.attachments.len(), 1, "got: {:?}", p.attachments);
    }

    /// Model output is untrusted. The repo argument must not become a way to
    /// read arbitrary files just because an agent wrote a path in a sentence.
    #[test]
    fn a_path_outside_the_repo_is_not_attached_even_with_a_repo_set() {
        let d = tempfile::tempdir().unwrap();
        let outside = d.path().parent().unwrap().join("other-agent-secret.md");
        std::fs::write(&outside, "別人的").unwrap();
        let p = process(&format!("看 {}", outside.display()), at(), 0, Some(d.path()));
        assert!(p.attachments.is_empty(), "leaked: {:?}", p.attachments);
    }
}

#[cfg(test)]
mod wiring_guard {

    fn body(src: &str) -> &str {
        &src[..src.find("#[cfg(test)]").unwrap_or(src.len())]
    }

    /// The reply a person is waiting on must be able to carry its files.
    #[test]
    fn the_interactive_reply_path_passes_the_agents_repo() {
        let src = include_str!("pipeline.rs");
        let b = body(src);
        let at = b
            .find("agent_reply::process(\n        &response.text")
            .expect("the main reply path must still call the shared processor");
        let window: String = b[at..].chars().take(200).collect();
        assert!(
            window.contains("Some(target.handle.repo_path.as_path())"),
            "the main path must pass the agent's own repo, not None:\n{window}"
        );
    }

    /// Cron replies are the ones most likely to be a bare "已寫入 …" line,
    /// because nobody is sitting there to push back.
    #[test]
    fn the_cron_path_passes_the_agents_repo() {
        let src = include_str!("../cron/scheduler.rs");
        let b = body(src);
        let at = b
            .find("agent_reply::process(")
            .expect("cron must still call the shared processor");
        let window: String = b[at..].chars().take(200).collect();
        assert!(
            window.contains("Some(agent.handle.repo_path.as_path())"),
            "cron must pass the agent's own repo:\n{window}"
        );
    }

    /// Containment is the only thing standing between "attach what you named"
    /// and "read any file on the machine". It must not be softened.
    #[test]
    fn the_detector_still_checks_containment_after_canonicalising() {
        let src = include_str!("mentioned_files.rs");
        let b = body(src);
        assert!(
            b.contains("canonicalize()") && b.contains("strip_prefix(root).ok()?"),
            "resolve-then-contain is the whole safety argument, and strip_prefix \
             is the single check that enforces it"
        );
        assert!(
            b.contains("starts_with('.')"),
            "dotfiles are what keep .env and .git out of reach"
        );
    }
}

#[cfg(test)]
mod reports_attach_tests {
    use std::path::Path;

    #[test]
    fn a_named_file_in_the_reports_dir_is_attached() {
        let data = tempfile::tempdir().unwrap();
        let repo = data.path().join("agents").join("小綠隊");
        let reports = data.path().join("reports").join("小綠隊");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&reports).unwrap();
        let file = reports.join("報告-範例.html");
        std::fs::write(&file, "<html>ok</html>").unwrap();

        let text = format!("報告做好了：{}，手機點開即可", file.display());
        let processed = super::process(
            &text,
            chrono::Utc::now(),
            0,
            Some(repo.as_path()),
        );
        let want = file.canonicalize().unwrap();
        assert!(
            processed.attachments.iter().any(|a| Path::new(a) == want),
            "reports-dir file must auto-attach; got {:?}",
            processed.attachments
        );
    }
}
