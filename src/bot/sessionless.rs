
use crate::bot::effort::EffortLevel;
use crate::bot::pipeline::{PipelineDecision, PipelineError};

/// One Telegram message to post.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outgoing {
    pub thread_id: Option<i32>,
    /// Quote this message (the last one in the batch). Sent with
    /// `allow_sending_without_reply`, so a message deleted in the meantime
    /// does not turn the answer into a permanent 400.
    pub reply_to: Option<i32>,
    pub text: String,
}

/// Builds the `[agent#model/effort/level]` tag from (agent, effort, model the
/// dispatcher reported). Injected so the plan stays free of the dispatcher.
pub(crate) type TagFn<'a> = &'a dyn Fn(&str, EffortLevel, Option<&str>) -> String;

/// Decide every message a sessionless outcome must post, in order.
///
/// `inbound_text` is the merged batch — used only to recognise a
/// safety-critical block, exactly as the ordinary path reads the message.
pub(crate) fn plan(
    outcome: &Result<PipelineDecision, PipelineError>,
    thread_id: Option<i32>,
    anchor: i32,
    inbound_text: &str,
    tag: TagFn<'_>,
) -> Vec<Outgoing> {
    let notice = |text: String| {
        vec![Outgoing {
            thread_id,
            reply_to: Some(anchor),
            text,
        }]
    };
    match outcome {
        Ok(PipelineDecision::Reply {
            reply,
            agent,
            effort,
            actual_model,
            split_chunks,
            ..
        }) => tagged_chunks(
            &tag(agent, *effort, actual_model.as_deref()),
            reply,
            split_chunks,
            thread_id,
            Some(anchor),
        ),
        Ok(PipelineDecision::CrossThreadReply {
            target_thread_id,
            forwarded_text,
            reply,
            agent,
            effort,
            actual_model,
            split_chunks,
            ..
        }) => {
            // Same shape as the ordinary handoff: the question mirrored into
            // the destination thread, then the tagged answer. Nothing quoted —
            // the batch lives in the source thread.
            let mut out = vec![Outgoing {
                thread_id: Some(*target_thread_id),
                reply_to: None,
                text: forwarded_text.clone(),
            }];
            out.extend(tagged_chunks(
                &tag(agent, *effort, actual_model.as_deref()),
                reply,
                split_chunks,
                Some(*target_thread_id),
                None,
            ));
            out
        }
        Ok(PipelineDecision::Blocked { agent, reasons, .. }) => {
            notice(format!("⛔ {agent} 回覆被審查擋下（{}）", reasons.join(", ")))
        }
        Ok(PipelineDecision::BlockedAfterRetry {
            source_thread_id,
            target_thread_id,
            agent,
            reasons,
            attempts,
            ..
        }) => {
            let category_list = if reasons.is_empty() {
                "（無分類）".to_string()
            } else {
                reasons.join(", ")
            };
            let safety = crate::reviewer::looks_safety_critical(inbound_text, reasons);
            let detail =
                crate::bot::teloxide_runner::blocked_notice(agent, *attempts, &category_list, safety);
            let detail_thread = target_thread_id.or(*source_thread_id);
            let cross = target_thread_id.is_some() && target_thread_id != source_thread_id;
            if !cross {
                return vec![Outgoing {
                    thread_id: detail_thread,
                    reply_to: Some(anchor),
                    text: detail,
                }];
            }
            vec![
                Outgoing {
                    thread_id: detail_thread,
                    reply_to: None,
                    text: detail,
                },
                Outgoing {
                    thread_id: *source_thread_id,
                    reply_to: Some(anchor),
                    text: if safety {
                        format!("💬 已在 [{agent}] 話題回覆。")
                    } else {
                        format!(
                            "⚠️ 你剛剛在這裡問的問題被路由到 [{agent}]，那邊兩次都被複審擋下。\n\
                             請切到 [{agent}] 的 thread 看完整原文 + 原因。"
                        )
                    },
                },
            ]
        }
        Ok(PipelineDecision::BoundaryDenied { agent, .. }) => {
            notice(format!("⛔ 沒權限用 {agent}（boundary）"))
        }
        // Silent on every path: kage does not acknowledge a chat it has no
        // business with.
        Ok(PipelineDecision::UnknownChat { .. }) => Vec::new(),
        Err(e) => notice(crate::bot::pipeline::describe_turn_failure(e)),
    }
}

/// The reply as messages: the pipeline's `[KAGE_SPLIT]` chunks (or the whole
/// reply when there is only one), each cut to what Telegram accepts, with the
/// tag on the first message only — the same rule as the ordinary batch path.
fn tagged_chunks(
    tag: &str,
    reply: &str,
    split_chunks: &[String],
    thread_id: Option<i32>,
    reply_to: Option<i32>,
) -> Vec<Outgoing> {
    use crate::bot::tg_sender::{MAX_CHARS_PER_MSG, split_text};
    let chunks: Vec<String> = if split_chunks.len() > 1 {
        split_chunks.to_vec()
    } else {
        vec![reply.to_string()]
    };
    chunks
        .iter()
        .enumerate()
        .flat_map(|(i, c)| {
            let body = if i == 0 { format!("{tag}\n{c}") } else { c.clone() };
            split_text(&body, MAX_CHARS_PER_MSG, MAX_CHARS_PER_MSG)
        })
        .enumerate()
        .map(|(i, text)| Outgoing {
            thread_id,
            reply_to: if i == 0 { reply_to } else { None },
            text,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(agent: &str, effort: EffortLevel, model: Option<&str>) -> String {
        format!("[{agent}#{}/L{}]", model.unwrap_or("default"), effort.as_u8())
    }

    fn reply(text: &str, split_chunks: Vec<&str>) -> Result<PipelineDecision, PipelineError> {
        Ok(PipelineDecision::Reply {
            chat_id: -100,
            reply: text.to_string(),
            agent: "旅遊".into(),
            effort: EffortLevel::L4,
            actual_model: Some("opus".into()),
            streamed_message_id: None,
            stream_text_stale: false,
            streamed_body: None,
            streamed_segments: Vec::new(),
            streamed_segment_ids: Vec::new(),
            streamed_unsent: Vec::new(),
            streamed_partial_ids: Vec::new(),
            superseded_draft_ids: Vec::new(),
            findings: Vec::new(),
            follow_ups: Vec::new(),
            segment_findings: Vec::new(),
            warnings: Vec::new(),
            self_scheduled: Vec::new(),
            out_attachments: Vec::new(),
            calendar_proposals: Vec::new(),
            job_proposals: Vec::new(),
            step_cards: Vec::new(),
            merge_requests: Vec::new(),
            split_chunks: split_chunks.into_iter().map(String::from).collect(),
        })
    }

    fn texts(out: &[Outgoing]) -> Vec<&str> {
        out.iter().map(|o| o.text.as_str()).collect()
    }

    #[test]
    fn a_plain_reply_is_posted_tagged_under_the_last_message_of_the_batch() {
        let out = plan(&reply("住宿確認好了", vec!["住宿確認好了"]), Some(4), 77, "", &tag);
        assert_eq!(
            out,
            vec![Outgoing {
                thread_id: Some(4),
                reply_to: Some(77),
                text: "[旅遊#opus/L4]\n住宿確認好了".into(),
            }],
            "回覆要送出：帶標籤、回在批次最後一則底下、同一個 thread"
        );
    }

    #[test]
    fn every_split_chunk_is_posted_and_only_the_first_carries_the_tag() {
        let out = plan(&reply("甲\n乙\n丙", vec!["甲", "乙", "丙"]), Some(4), 77, "", &tag);
        assert_eq!(texts(&out), vec!["[旅遊#opus/L4]\n甲", "乙", "丙"], "三段都要送");
        assert_eq!(out[0].reply_to, Some(77));
        assert!(
            out[1..].iter().all(|o| o.reply_to.is_none() && o.thread_id == Some(4)),
            "續段接在同一個 thread、不再引用"
        );
    }

    #[test]
    fn a_chunk_longer_than_telegram_accepts_is_cut_not_rejected() {
        let long = "字".repeat(crate::bot::tg_sender::MAX_CHARS_PER_MSG * 2);
        let out = plan(&reply(&long, vec![&long]), Some(4), 77, "", &tag);
        assert!(out.len() >= 2, "超過上限要切開，不能整則被 TG 拒收");
        let total: usize = out.iter().map(|o| o.text.matches('字').count()).sum();
        assert_eq!(total, long.chars().count(), "切開後一個字都不能少");
    }

    #[test]
    fn a_cross_thread_reply_goes_to_the_target_thread_with_the_question_first() {
        let outcome = Ok(PipelineDecision::CrossThreadReply {
            chat_id: -100,
            target_thread_id: 5,
            forwarded_text: "原問題".into(),
            reply: "答案".into(),
            agent: "小綠隊".into(),
            effort: EffortLevel::L3,
            actual_model: None,
            findings: Vec::new(),
            streamed_partial_ids: Vec::new(),
            split_chunks: vec!["答案".into()],
            follow_ups: Vec::new(),
            warnings: Vec::new(),
            self_scheduled: Vec::new(),
            out_attachments: Vec::new(),
            calendar_proposals: Vec::new(),
            job_proposals: Vec::new(),
            step_cards: Vec::new(),
            merge_requests: Vec::new(),
        });
        let out = plan(&outcome, Some(2), 77, "", &tag);
        assert_eq!(texts(&out), vec!["原問題", "[小綠隊#default/L3]\n答案"]);
        assert!(out.iter().all(|o| o.thread_id == Some(5) && o.reply_to.is_none()));
    }

    #[test]
    fn a_failed_turn_says_so_instead_of_going_silent() {
        let err: Result<PipelineDecision, PipelineError> = Err(PipelineError::Audit(
            std::io::Error::other("disk full"),
        ));
        let out = plan(&err, Some(4), 77, "", &tag);
        assert_eq!(out.len(), 1, "失敗也要讓人看到");
        assert_eq!(
            out[0].text,
            crate::bot::pipeline::describe_turn_failure(match &err {
                Err(e) => e,
                Ok(_) => unreachable!(),
            })
        );
        assert_eq!(out[0].reply_to, Some(77));
    }

    #[test]
    fn blocks_and_denials_leave_a_notice() {
        let blocked = Ok(PipelineDecision::Blocked {
            chat_id: -100,
            agent: "健康".into(),
            reasons: vec!["pii".into()],
        });
        let out = plan(&blocked, Some(7), 77, "", &tag);
        assert_eq!(texts(&out), vec!["⛔ 健康 回覆被審查擋下（pii）"]);

        let denied = Ok(PipelineDecision::BoundaryDenied { chat_id: -100, agent: "學習".into() });
        let out = plan(&denied, Some(6), 77, "", &tag);
        assert_eq!(texts(&out), vec!["⛔ 沒權限用 學習（boundary）"]);
    }

    #[test]
    fn a_block_after_retry_uses_the_canned_notice_and_never_the_blocked_text() {
        let outcome = Ok(PipelineDecision::BlockedAfterRetry {
            chat_id: -100,
            source_thread_id: Some(7),
            source_message_id: 77,
            target_thread_id: None,
            agent: "健康".into(),
            reasons: vec!["pii".into()],
            final_reply: "不該出現的原文".into(),
            attempts: 2,
        });
        let out = plan(&outcome, Some(7), 77, "隨便問問", &tag);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].text,
            crate::bot::teloxide_runner::blocked_notice("健康", 2, "pii", false)
        );
        assert!(!out[0].text.contains("不該出現的原文"));
        assert_eq!((out[0].thread_id, out[0].reply_to), (Some(7), Some(77)));
    }

    #[test]
    fn an_unknown_chat_stays_silent_like_every_other_path() {
        let out = plan(&Ok(PipelineDecision::UnknownChat { chat_id: 1 }), None, 77, "", &tag);
        assert!(out.is_empty());
    }

    /// The production half of the runner, without its test module and with
    /// comments stripped, so a needle mentioned in prose cannot satisfy a guard.
    fn runner_production() -> String {
        let src = include_str!("teloxide_runner.rs");
        let cut = src.find("#[cfg(test)]").unwrap_or(src.len());
        src[..cut]
            .lines()
            .map(|l| match l.find("//") {
                Some(i) => &l[..i],
                None => l,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn body_of(src: &str, signature: &str) -> String {
        let start = src.find(signature).unwrap_or_else(|| panic!("找不到 {signature}"));
        let rest = &src[start..];
        let open = rest.find('{').unwrap();
        let mut depth = 0usize;
        for (i, c) in rest[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return rest[..open + i + 1].to_string();
                    }
                }
                _ => {}
            }
        }
        panic!("{signature} 沒有結尾");
    }

    /// Call-site guard: the bug was never in a helper — it was the caller
    /// looking at the outcome only for `Err`. The outcome must be handed on.
    #[test]
    fn the_sessionless_dispatch_hands_its_outcome_to_delivery() {
        let src = runner_production();
        let f = body_of(&src, ["async fn dispatch_collected", "_sessionless("].concat().as_str());
        let deliver = ["deliver_sessionless", "_outcome("].concat();
        let at = f.find(&deliver).expect("sessionless 的結果要交給送出函式，不能只看 Err");
        let call = &f[at..];
        let call = &call[..call.find(".await").expect("要 await")];
        assert!(call.contains("&outcome"), "交出去的要是 handle_inbound 的結果：{call}");
        assert!(
            !f.contains(["if let Err(e) = ", "outcome"].concat().as_str()),
            "只看 Err 的舊寫法就是吃掉回覆的那一行"
        );
    }

    /// Call-site guard: everything the ordinary batch path does with a reply,
    /// the sessionless delivery must do too — or the agent says 「按確認就會加」
    /// or 「排好了」 and nothing exists.
    #[test]
    fn the_sessionless_delivery_posts_the_plan_and_every_side_effect() {
        let src = runner_production();
        let f = body_of(&src, ["async fn deliver_sessionless", "_outcome("].concat().as_str());
        for needle in [
            ["sessionless::", "plan("].concat(),
            ["book_self", "_scheduled("].concat(),
            ["send_outbound", "_attachments("].concat(),
            ["post_follow", "_ups("].concat(),
            ["send_calendar", "_proposals("].concat(),
            ["relay_delivery::", "deliver("].concat(),
            ["allow_sending", "_without_reply(true)"].concat(),
        ] {
            assert!(f.contains(&needle), "sessionless 送出少了 {needle}");
        }
    }
}
