#![cfg(test)]
//! Inbound files at the handler boundary: what is fetched, and that the
//! sender hears about anything that was not.
use std::sync::{Arc, Mutex};

use hyper::{Body, Request, Response, StatusCode, service::service_fn};
use tokio::net::TcpListener;

use crate::bot::inbound_media::tests::{document, message, message_json, video};
use crate::bot::outbound::Tg;

const MB: u64 = 1024 * 1024;
const SENT: &str = r#"{"ok":true,"result":{"message_id":73,"date":1,"chat":{"id":22,"type":"private","first_name":"sample"},"text":"sent"}}"#;
const TOO_BIG: &str = r#"{"ok":false,"error_code":400,"description":"Bad Request: file is too big"}"#;
const REPLY_GONE: &str = r#"{"ok":false,"error_code":400,"description":"Bad Request: message to be replied not found"}"#;

/// A stand-in Bot API: records every call and serves two files by id.
struct Api {
    url: String,
    calls: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
}

impl Api {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let seen = seen.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req| answer(req, seen.clone()));
                    let _ = hyper::server::conn::Http::new()
                        .http1_only(true)
                        .serve_connection(socket, service)
                        .await;
                });
            }
        });
        Self { url, calls }
    }

    fn bot(&self) -> Tg {
        let client = teloxide::net::default_reqwest_settings().build().unwrap();
        Tg::new(teloxide::Bot::with_client("123:test", client).set_api_url(self.url.parse().unwrap()))
    }

    /// The calls to `method`, once there are at least `want` of them (the
    /// arrival notice is sent on its own task) or two seconds have passed.
    async fn calls_when(&self, method: &str, want: usize) -> Vec<serde_json::Value> {
        for _ in 0..100 {
            if self.calls(method).len() >= want {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        self.calls(method)
    }

    fn calls(&self, method: &str) -> Vec<serde_json::Value> {
        let calls = self.calls.lock().unwrap();
        calls.iter().filter(|(m, _)| m == method).map(|(_, body)| body.clone()).collect()
    }
}

async fn answer(
    req: Request<Body>,
    seen: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
) -> Result<Response<Body>, std::io::Error> {
    let path = req.uri().path().to_string();
    let bytes = hyper::body::to_bytes(req.into_body()).await.map_err(std::io::Error::other)?;
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    let method = path.rsplit('/').next().unwrap_or_default().to_ascii_lowercase();
    let (status, response): (StatusCode, Vec<u8>) = if path == "/file/bot123:test/videos/file_7.mp4" {
        (StatusCode::OK, b"sample video bytes".to_vec())
    } else if method == "getfile" {
        match body["file_id"].as_str() {
            Some("vid-1") => (
                StatusCode::OK,
                br#"{"ok":true,"result":{"file_id":"vid-1","file_unique_id":"u1","file_size":18,"file_path":"videos/file_7.mp4"}}"#.to_vec(),
            ),
            _ => (StatusCode::BAD_REQUEST, TOO_BIG.as_bytes().to_vec()),
        }
    } else if method == "sendmessage" && body["reply_to_message_id"] == 599 {
        // A slow answer, to show that nothing waits for the notice.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        (StatusCode::OK, SENT.as_bytes().to_vec())
    } else if method == "sendmessage" && body["reply_to_message_id"] == 404 {
        (StatusCode::BAD_REQUEST, REPLY_GONE.as_bytes().to_vec())
    } else {
        (StatusCode::OK, SENT.as_bytes().to_vec())
    };
    seen.lock().unwrap().push((method, body));
    Ok(Response::builder().status(status).body(Body::from(response)).unwrap())
}

/// The call site, exercised for real: a video above the download limit and
/// nothing else. The sender is answered under their message, no download is
/// attempted and no turn starts.
#[tokio::test]
async fn an_oversized_video_is_answered_on_arrival() {
    let api = Api::start().await;
    let tg = api.bot();
    let (services, _data) = super::handler_container_tests::smoke_services(&tg);
    super::handle_message(tg.clone(), message(51, video(30 * MB)), services.clone())
        .await
        .unwrap();
    let notices = api.calls_when("sendmessage", 1).await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0]["chat_id"], 22);
    assert_eq!(notices[0]["reply_to_message_id"], 51);
    let text = notices[0]["text"].as_str().unwrap();
    assert!(text.contains("這個影片有 30 MB"), "{text}");
    assert!(api.calls("getfile").is_empty(), "an oversized file is never requested");
}

/// A video within the limit and no caption is taken in as a message of its
/// own: it gets the same receipt a photo does instead of ending at the
/// empty-message check, and nothing is said about its size.
#[tokio::test]
async fn a_video_within_the_limit_is_taken_in() {
    let api = Api::start().await;
    let tg = api.bot();
    let (services, _data) = super::handler_container_tests::smoke_services(&tg);
    super::handle_message(tg.clone(), message(56, video(3 * MB)), services.clone())
        .await
        .unwrap();
    let sent = api.calls("sendmessage");
    assert_eq!(sent.len(), 1, "the receipt for a held message: {sent:?}");
    assert_eq!(sent[0]["reply_to_message_id"], 56);
    assert!(!sent[0]["text"].as_str().unwrap().contains("上限"), "{sent:?}");
}

/// The same for a document, and for a stranger nothing is said at all.
#[tokio::test]
async fn an_oversized_document_is_answered_and_a_stranger_is_not() {
    let api = Api::start().await;
    let tg = api.bot();
    let (services, _data) = super::handler_container_tests::smoke_services(&tg);
    let mut stranger = message_json(52, document(30 * MB, "application/zip"));
    stranger["chat"]["id"] = 99.into();
    stranger["from"]["id"] = 99.into();
    super::handle_message(tg.clone(), serde_json::from_value(stranger).unwrap(), services.clone())
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(api.calls("sendmessage").is_empty(), "the allowlist gate comes first");
    super::handle_message(tg.clone(), message(53, document(30 * MB, "application/zip")), services.clone())
        .await
        .unwrap();
    let notices = api.calls_when("sendmessage", 1).await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0]["text"].as_str().unwrap().contains("這個檔案有 30 MB"));
}

/// An album item is buffered without a word; it is answered when its album
/// is flushed, under the item itself.
#[tokio::test]
async fn an_oversized_video_inside_an_album_is_answered_when_the_album_is_flushed() {
    let api = Api::start().await;
    let tg = api.bot();
    let (services, _data) = super::handler_container_tests::smoke_services(&tg);
    let mut item = video(30 * MB);
    item["media_group_id"] = "album-1".into();
    super::handle_message(tg.clone(), message(54, item), services.clone())
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(api.calls("sendmessage").is_empty(), "who the album is for is not known yet");
    tokio::time::sleep(crate::bot::media_group::FLUSH_DELAY).await;
    let notices = api.calls_when("sendmessage", 1).await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0]["reply_to_message_id"], 54);
    assert!(api.calls("getfile").is_empty(), "never fetched");
}

/// The notice is sent on its own task: the handler returns at once even
/// when Telegram is slow to accept the notice.
#[tokio::test]
async fn a_slow_notice_does_not_hold_the_handler_back() {
    let api = Api::start().await;
    let tg = api.bot();
    let (services, _data) = super::handler_container_tests::smoke_services(&tg);
    let handled = super::handle_message(tg.clone(), message(599, video(30 * MB)), services.clone());
    tokio::time::timeout(std::time::Duration::from_millis(800), handled)
        .await
        .expect("the handler must not wait for the notice")
        .unwrap();
}

/// Downloads at the HTTP boundary: the video is saved under the message's
/// attachment folder, and the file Telegram refuses is reported to the sender
/// in the same topic.
#[tokio::test]
async fn fetched_files_are_saved_and_a_refused_one_is_reported() {
    let api = Api::start().await;
    let tg = api.bot();
    let data = tempfile::tempdir().unwrap();
    let mut value = message_json(55, video(MB));
    value["message_thread_id"] = 7.into();
    value["is_topic_message"] = true.into();
    value["chat"] = serde_json::json!({"id": 22, "type": "supergroup", "title": "sample", "is_forum": true});
    let msg: teloxide::types::Message = serde_json::from_value(value).unwrap();
    let ids = ["vid-1".to_string(), "refused-1".to_string()];
    let turn = super::AttachmentTurn::of(&msg);
    let (saved, failed) = super::fetch_inbound_attachments(&tg, turn, data.path(), &ids).await;
    assert_eq!(saved, vec![data.path().join("attachments").join("55").join("file_7.mp4")]);
    assert_eq!(std::fs::read(&saved[0]).unwrap(), b"sample video bytes");
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(failed[0].contains("file is too big"), "{failed:?}");
    assert!(!failed[0].contains("123:test"), "no token in the error: {failed:?}");
    let notices = api.calls("sendmessage");
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0]["message_thread_id"], 7);
    assert!(notices[0]["text"].as_str().unwrap().contains("有 1 個附件超過"), "{notices:?}");

    let (saved, failed) = super::fetch_inbound_attachments(&tg, turn, data.path(), &ids[..1]).await;
    assert_eq!((saved.len(), failed.len()), (1, 0));
    assert_eq!(api.calls("sendmessage").len(), 1, "nothing to report when everything arrived");
}

/// A caption that only tags another member is members talking to each
/// other: kage says nothing, also not about the size of the file.
#[tokio::test]
async fn an_oversized_file_between_members_is_left_alone() {
    let api = Api::start().await;
    let tg = api.bot();
    let (services, _data) = super::handler_container_tests::smoke_services(&tg);
    // The member has posted before, so their handle is known.
    let mut earlier = message_json(60, serde_json::json!({"location": {"longitude": 121.0, "latitude": 25.0}}));
    earlier["from"]["username"] = "sample_member".into();
    super::handle_message(tg.clone(), serde_json::from_value(earlier).unwrap(), services.clone())
        .await
        .unwrap();
    let mut tagged = video(30 * MB);
    tagged["caption"] = "@sample_member 看這段".into();
    tagged["caption_entities"] = serde_json::json!([{"type": "mention", "offset": 0, "length": 14}]);
    let mut tagged = message_json(61, tagged);
    tagged["from"]["username"] = "sample_member".into();
    let tagged: teloxide::types::Message = serde_json::from_value(tagged).unwrap();
    assert_eq!(super::oversize_notice_for(&services, &tagged), None);
    super::handle_message(tg.clone(), tagged, services.clone()).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(api.calls("sendmessage").is_empty(), "{:?}", api.calls("sendmessage"));

    let plain = message(62, video(30 * MB));
    assert!(super::oversize_notice_for(&services, &plain).is_some(), "addressed to kage: answered");

    // An album is one message to its reader: the caption on one item speaks
    // for the items that carry none.
    let tagged: teloxide::types::Message = {
        let mut item = video(MB);
        item["caption"] = "@sample_member 看這段".into();
        item["caption_entities"] = serde_json::json!([{"type": "mention", "offset": 0, "length": 14}]);
        let mut value = message_json(63, item);
        value["from"]["username"] = "sample_member".into();
        serde_json::from_value(value).unwrap()
    };
    let between_members = [tagged, message(64, video(30 * MB))];
    assert_eq!(super::oversize_notices_for_album(&services, &between_members), vec![]);
    let to_kage = [message(65, video(MB)), message(66, video(30 * MB)), message(67, document(30 * MB, "application/zip"))];
    let notices = super::oversize_notices_for_album(&services, &to_kage);
    assert_eq!(
        notices.iter().map(|(id, _)| id.0).collect::<Vec<_>>(),
        vec![66, 67],
        "each oversized item is answered under itself"
    );
}

/// A caption that calls the bot by its @username speaks for the album, even
/// when another caption on it tags a member: the same order as on a single
/// message, where calling the bot outranks tagging a person.
#[tokio::test]
async fn an_album_that_calls_the_bot_is_answered_even_when_another_caption_tags_a_member() {
    let api = Api::start().await;
    let tg = api.bot();
    let (services, _data) = super::handler_container_tests::smoke_services(&tg);
    let mut earlier = message_json(70, serde_json::json!({"location": {"longitude": 121.0, "latitude": 25.0}}));
    earlier["from"]["username"] = "sample_member".into();
    super::handle_message(tg.clone(), serde_json::from_value(earlier).unwrap(), services.clone())
        .await
        .unwrap();
    let captioned = |id: i32, mut item: serde_json::Value, caption: &str, mention_len: usize| -> teloxide::types::Message {
        item["caption"] = caption.into();
        item["caption_entities"] = serde_json::json!([{"type": "mention", "offset": 0, "length": mention_len}]);
        let mut value = message_json(id, item);
        value["from"]["username"] = "sample_member".into();
        serde_json::from_value(value).unwrap()
    };
    let to_member = captioned(71, video(MB), "@sample_member 看這段", 14);
    let to_bot = captioned(72, video(30 * MB), "@kage_smoke_bot 這段幫我看", 15);
    assert!(super::calls_the_bot(&services, &to_bot));
    assert!(!super::calls_the_bot(&services, &to_member));
    assert!(!super::calls_the_bot(&services, &message(73, video(MB))));

    let album = [to_member.clone(), to_bot.clone(), message(73, document(30 * MB, "application/zip"))];
    let notices = super::oversize_notices_for_album(&services, &album);
    assert_eq!(notices.iter().map(|(id, _)| id.0).collect::<Vec<_>>(), vec![72, 73], "{notices:?}");
    // The order of the items does not matter.
    let album = [to_bot, to_member.clone()];
    assert_eq!(super::oversize_notices_for_album(&services, &album).len(), 1);
    // Without the call, the member-to-member caption still silences the album.
    let album = [to_member.clone(), message(74, video(30 * MB))];
    assert_eq!(super::oversize_notices_for_album(&services, &album), vec![]);
    assert!(super::album_is_between_members(&services, &album));
    assert!(!super::album_is_between_members(&services, &[message(75, video(MB)), message(76, video(MB))]));

    // And the whole album is left alone: its downloadable video is not
    // fetched, and nothing is posted or reacted to.
    let before = api.calls.lock().unwrap().len();
    let album = vec![to_member, message(77, video(MB))];
    super::dispatch_media_group(tg.clone(), services.clone(), album).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let after: Vec<String> = api.calls.lock().unwrap()[before..].iter().map(|(method, _)| method.clone()).collect();
    assert!(after.is_empty(), "{after:?}");
}

/// A note threaded under a message that no longer exists is still delivered.
#[tokio::test]
async fn a_note_still_arrives_when_the_message_it_answers_is_gone() {
    let api = Api::start().await;
    let tg = api.bot();
    let msg = message(404, video(30 * MB));
    super::tell_sender(&tg, msg.chat.id.0, msg.thread_id, Some(msg.id), "note").await;
    let sent = api.calls("sendmessage");
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[0]["reply_to_message_id"], 404);
    assert!(sent[1].get("reply_to_message_id").is_none(), "{sent:?}");
    assert_eq!(sent[1]["text"], "note");
}

/// One top-level `fn` of the non-test source.
fn fn_body(sig: &str) -> &'static str {
    let src: &'static str = include_str!("../teloxide_runner.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    let start = src.find(sig).unwrap_or_else(|| panic!("{sig} must exist"));
    let rest = &src[start..];
    let end = ["\nasync fn ", "\nfn ", "\npub(crate) async fn ", "\npub(crate) fn "]
        .iter()
        .filter_map(|next| rest[1..].find(next))
        .min()
        .map(|i| i + 1)
        .unwrap_or(rest.len());
    &rest[..end]
}

fn call(function: &str, args: &str) -> String {
    format!("{function}({args})")
}

/// Every way a message reaches a turn selects its files through the one
/// selection, so a video is fetched on each of them.
#[test]
fn every_inbound_path_selects_files_through_the_shared_selection() {
    let selection = fn_body("fn collect_attachment_file_ids(");
    assert!(selection.contains(&call("inbound_media::fetchable_file_ids", "msg")), "{selection}");

    let single = fn_body("async fn handle_message(");
    let picks = single
        .find(&call("let attachment_file_ids = collect_attachment_file_ids", "&msg"))
        .expect("the single-message path selects through the shared helper");
    let bail = single
        .find("if raw_text.is_empty() && attachment_file_ids.is_empty()")
        .expect("the empty-message bail still exists");
    assert!(picks < bail, "a video with no caption must not be dropped");
    assert_eq!(single.matches(".photo()").count(), 0, "no second, narrower selection");

    let album = fn_body("async fn dispatch_media_group(");
    assert!(album.contains(&call("inbound_media::album", "&batch")), "{album}");
    assert!(album.contains(&call("inbound_media::only_oversized", "&batch")));
    assert_eq!(album.matches(".photo()").count(), 0, "no second, narrower selection");
}

/// The arrival notice is decided before the album branch, so no path skips
/// it, and through the check that leaves members' own conversations alone.
#[test]
fn the_oversize_notice_runs_before_any_path_can_return() {
    let body = fn_body("async fn handle_message(");
    let notice = body
        .find(&format!("None => {},", call("oversize_notice_for", "&services, &msg")))
        .expect("handle_message reports an oversized file");
    let gate = body.find("is_registered_user(").expect("allowlist gate");
    let album = body.find("if let Some(group_id) = msg.media_group_id()").expect("album branch");
    assert!(gate < notice && notice < album);
    assert!(body.contains("let on_arrival = match msg.media_group_id() {\n        Some(_) => None,"));

    // An album's items are answered together, before the album can return.
    let flushed = fn_body("async fn dispatch_media_group(");
    let notices = flushed
        .find(&call("in oversize_notices_for_album", "&services, &batch"))
        .expect("the album path reports its oversized files");
    let done = flushed.find(&call("inbound_media::only_oversized", "&batch")).expect("early return");
    assert!(notices < done);
    assert!(flushed.contains(&call("tell_sender", "&bot, chat_id, thread_id, Some(message_id), &notice")));

    let decided = fn_body("fn oversize_notice_for(");
    assert!(decided.contains(&call("inbound_media::oversize_notice", "msg")));
    assert!(decided.contains(&call("(!only_tags_other_members", "services, msg")));
    let together = fn_body("fn oversize_notices_for_album(");
    assert!(together.contains(&call("album_is_between_members", "services, batch")));
    let between = fn_body("fn album_is_between_members(");
    assert!(between.contains(&call("calls_the_bot", "services, item")));
    assert!(between.contains(&call("only_tags_other_members", "services, item")));
    // Such an album is left alone altogether: nothing on it is collected,
    // fetched or dispatched.
    let skipped = flushed
        .find(&format!("if {} {{", call("album_is_between_members", "&services, &batch")))
        .expect("the album path stays out of members' albums");
    let rest = &flushed[skipped..];
    assert!(rest[..rest.find("\n    }\n").unwrap()].contains("return Ok(());"));
    for later in ["services.multimsg.collect(", "offer_to_implicit_debounce(", "dispatch_inbound_unit("] {
        assert!(skipped < flushed.find(later).expect(later), "{later} comes after the check");
    }
    let called = fn_body("fn calls_the_bot(");
    assert!(called.contains(&format!("mention_detect::{}(caption, entities, &services.bot_username)", "addresses_bot")));
    assert!(together.contains(&call("inbound_media::oversize_notice", "item")));
    let tagged = fn_body("fn only_tags_other_members(");
    assert!(tagged.contains(&format!("{}(services, ", "route_mentions")));
}

/// Each file is downloaded once, through the helper that reports failures.
#[test]
fn every_file_is_downloaded_once_through_the_reporting_helper() {
    let source: &'static str = include_str!("../teloxide_runner.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    let direct = format!("{}(", "download_tg_file");
    assert_eq!(
        source.matches(&direct).count(),
        3,
        "its definition, the reporting helper, and the voice transcription; no silent loop"
    );
    let fetch = format!("{}(", "fetch_inbound_attachments");
    let unit = fn_body("async fn dispatch_inbound_unit(");
    assert_eq!(unit.matches(&fetch).count(), 1, "absorbed files are not downloaded a second time");
    assert!(unit.contains("&attachment_file_ids,"));
    let later = fn_body("async fn dispatch_collected_sessionless(");
    assert_eq!(later.matches(&fetch).count(), 1);
    let helper = fn_body("async fn fetch_inbound_attachments(");
    assert!(helper.contains(&call("inbound_media::failed_download_notice", "&failed")));
    assert!(helper.contains(&call("tell_sender", "bot, turn.chat_id, turn.thread_id, None, &notice")));
}

/// A message queued behind a running turn carries every file it fetched.
#[test]
fn a_queued_message_carries_the_files_it_fetched() {
    let unit = fn_body("async fn dispatch_inbound_unit(");
    assert!(unit.contains("attachments: attachments.clone(),"), "all files of the unit, as saved");
    assert!(unit.contains("failed_downloads: failed.len(),"), "and how many it could not fetch");
}

/// The turn that absorbs queued messages takes their files as they are.
#[test]
fn an_absorbing_turn_takes_over_the_queued_files() {
    let unit = fn_body("async fn dispatch_inbound_unit(");
    assert!(unit.contains(&call(
        "inbound.attachments.extend",
        "absorbed_jobs().flat_map(|j| j.attachments.iter().cloned())"
    )));
}

/// The agent is told once how many files are missing, after the turn text is
/// rebuilt from the queue, counting the message's own and the absorbed ones'.
#[test]
fn the_agent_is_told_once_how_many_files_are_missing() {
    let noted = format!("{}(", "inbound_media::with_failed_downloads");
    let unit = fn_body("async fn dispatch_inbound_unit(");
    assert_eq!(unit.matches(&noted).count(), 1, "said once");
    let merged = unit.find("queue::merge_batch_text(&batch)").expect("the text is rebuilt from the queue");
    assert!(merged < unit.find(&noted).unwrap(), "a note added before the rebuild would be lost");
    assert!(
        unit.contains("failed.len() + absorbed_jobs().map(|j| j.failed_downloads).sum::<usize>()"),
        "the message's own and the absorbed ones' misses both count"
    );
    assert!(unit.contains("std::mem::take(&mut inbound.text), missing)"));
    let later = fn_body("async fn dispatch_collected_sessionless(");
    assert!(later.contains(&format!("{noted}text, failed.len())")));
}

// --- Videos are prepared for reading by the turn that answers them. ---

fn media<'a>(
    data: &'a std::path::Path,
    voice: &'a crate::config::schema::VoiceSpec,
    video: &'a crate::config::schema::VideoSpec,
    tools: Option<crate::bot::video_digest::Tools>,
) -> super::MediaContext<'a> {
    super::MediaContext { data_dir: data, voice, video, tools, limits: Default::default() }
}

fn voice_off() -> crate::config::schema::VoiceSpec {
    crate::config::schema::VoiceSpec { stt: crate::config::schema::SttMode::Off, ..Default::default() }
}

/// A sample video alone in a new folder under `root`.
fn fresh_clip(root: &std::path::Path, folder: &str) -> std::path::PathBuf {
    let dir = root.join(folder);
    std::fs::create_dir_all(&dir).unwrap();
    crate::bot::video_digest::tests::sample_video(&dir)
}

fn lines_about(video: &std::path::Path) -> String {
    crate::bot::video_digest::saved_notes(video).unwrap_or_default()
}

/// With the video tools present, each video among a turn's files is followed
/// by its own contact sheets and the lines about it are kept beside it; the
/// other files keep their place. Switched off, nothing is made; without the
/// tools or with the turn's time for videos used up, the file is handed over
/// as it is with a line saying so.
#[tokio::test]
async fn each_video_of_a_turn_is_followed_by_its_contact_sheets() {
    use crate::bot::video_digest::tests::{PROBE, stand_in_tools};
    let data = tempfile::tempdir().unwrap();
    let toolbox = tempfile::tempdir().unwrap();
    let tools = stand_in_tools(toolbox.path(), PROBE, "");
    let clip = fresh_clip(data.path(), "57");
    let dir = clip.parent().unwrap().to_path_buf();
    let text = dir.join("notes.txt");
    std::fs::write(&text, "x").unwrap();
    let second = dir.join("second.MOV");
    std::fs::copy(&clip, &second).unwrap();
    let calls = || std::fs::read_to_string(toolbox.path().join("calls.log")).unwrap_or_default().lines().count();
    let (voice, on) = (voice_off(), crate::config::schema::VideoSpec::default());

    let context = media(data.path(), &voice, &on, Some(tools.clone()));
    let mut files = vec![clip.clone(), text.clone(), second.clone()];
    super::prepare_videos(&context, &mut files).await;
    assert_eq!(
        files,
        vec![
            clip.clone(),
            dir.join("file_7-sheet-1.jpg"),
            dir.join("file_7-sheet-2.jpg"),
            text.clone(),
            second.clone(),
            dir.join("second-sheet-1.jpg"),
            dir.join("second-sheet-2.jpg"),
        ]
    );
    let about = lines_about(&clip);
    assert!(about.starts_with("[影片 file_7.mp4：") && about.contains("附 2 張拼圖共 16 格"), "{about}");
    assert_eq!(about.lines().count(), 1, "voice input is off, so no transcript line: {about}");
    assert!(lines_about(&second).starts_with("[影片 second.MOV："));
    assert_eq!(calls(), 4, "facts and frames for each video; no soundtrack with voice input off");
    assert!(!dir.join("file_7-sound.wav").exists());

    let off = crate::config::schema::VideoSpec { digest: false, ..Default::default() };
    let unprepared = fresh_clip(data.path(), "58");
    let mut files = vec![unprepared.clone(), text.clone()];
    super::prepare_videos(&media(data.path(), &voice, &off, Some(tools.clone())), &mut files).await;
    assert_eq!(files, vec![unprepared.clone(), text.clone()]);
    assert_eq!(lines_about(&unprepared), "");

    let untooled = fresh_clip(data.path(), "59");
    let mut files = vec![untooled.clone()];
    super::prepare_videos(&media(data.path(), &voice, &on, None), &mut files).await;
    assert_eq!(files, vec![untooled.clone()]);
    assert!(lines_about(&untooled).contains("沒有安裝 ffmpeg"), "{}", lines_about(&untooled));

    let late = fresh_clip(data.path(), "60");
    let mut spent = media(data.path(), &voice, &on, Some(tools));
    spent.limits.turn = std::time::Duration::ZERO;
    let mut files = vec![late.clone(), text.clone()];
    super::prepare_videos(&spent, &mut files).await;
    assert_eq!(files, vec![late.clone(), text]);
    assert_eq!(lines_about(&late), crate::bot::video_digest::out_of_time_note(&late));
    assert!(lines_about(&late).contains("時間已經用完") && lines_about(&late).contains("file_7.mp4"));
    assert_eq!(calls(), 4, "no tool ran for the last three");
}

/// The soundtrack is transcribed when voice input is on. A transcription
/// that fails, and a soundtrack that could not be taken at all, are each
/// said in one line; the sheets are kept either way.
#[tokio::test]
async fn a_soundtrack_that_cannot_be_transcribed_is_said_in_one_line() {
    use crate::bot::video_digest::tests::{PROBE, stand_in_tools};
    let data = tempfile::tempdir().unwrap();
    let toolbox = tempfile::tempdir().unwrap();
    let tools = stand_in_tools(toolbox.path(), PROBE, "");
    let clip = fresh_clip(data.path(), "61");
    // Voice input on, pointed at an environment that does not exist.
    let voice = crate::config::schema::VoiceSpec {
        venv: Some(data.path().join("no-such-venv")),
        ..Default::default()
    };
    let spec = crate::config::schema::VideoSpec::default();
    let mut files = vec![clip.clone()];
    super::prepare_videos(&media(data.path(), &voice, &spec, Some(tools)), &mut files).await;
    assert_eq!(files.len(), 3, "the video and both sheets: {files:?}");
    let about = lines_about(&clip);
    assert_eq!(about.lines().count(), 2, "{about}");
    assert_eq!(about.lines().nth(1), Some("[影片 file_7.mp4 的聲音沒能轉成文字。]"));
    let calls = std::fs::read_to_string(toolbox.path().join("calls.log")).unwrap();
    assert_eq!(calls.lines().count(), 3, "facts, frames, soundtrack: {calls}");
    assert!(!clip.with_file_name("file_7-sound.wav").exists(), "the soundtrack file is not kept");

    let toolbox = tempfile::tempdir().unwrap();
    let no_sound = stand_in_tools(toolbox.path(), PROBE, "case \"$*\" in *sound.wav) exit 1 ;; esac");
    let clip = fresh_clip(data.path(), "62");
    let mut files = vec![clip.clone()];
    super::prepare_videos(&media(data.path(), &voice, &spec, Some(no_sound)), &mut files).await;
    assert_eq!(files.len(), 3, "{files:?}");
    let about = lines_about(&clip);
    assert_eq!(about.lines().nth(1), Some("[影片 file_7.mp4 的聲音沒能取出，沒有轉文字。]"), "{about}");
}

/// Videos are prepared by the turn that answers them — after it holds the
/// lane, after the files of the messages it absorbed are in, once it is on
/// record and its stop button is up, before the agent is called — and never
/// by the download on a message's way in, where a minute of work would hold
/// back the receipt and let later messages overtake it. Nothing made from a
/// video is written into the sender's text, which is what routing reads.
#[test]
fn videos_are_prepared_inside_the_turn_not_on_the_way_in() {
    // The function alone: `fn_body` runs on to the next top-level `fn`.
    let download = fn_body("async fn fetch_inbound_attachments(").split("\n}\n").next().unwrap();
    assert!(download.contains("download_tg_file(bot, file_id, &attach_dir)"));
    assert!(!download.contains("video_digest") && !download.contains("prepare_video"));

    // Each path prepares once, in the form ⏹ can stop, inside the turn's
    // controls: before those are up there is no button to press.
    let plain = format!("{}(", "prepare_videos");
    let stoppable = format!("{}(", "prepare_videos_unless_stopped");
    let controls = format!("{}(", "turn_control::run");

    let unit = fn_body("async fn dispatch_inbound_unit(");
    assert_eq!(unit.matches(&plain).count(), 0, "a plain call cannot be stopped");
    assert_eq!(unit.matches(&stoppable).count(), 1);
    assert_eq!(unit.matches(&controls).count(), 1);
    let prepared = unit
        .find(&format!(
            "        {}.await;",
            call("prepare_videos_unless_stopped", "&MediaContext::of(&services), &mut inbound.attachments")
        ))
        .expect("the turn prepares its videos");
    let order = [
        "agent_lock.lock().await",
        "queue::merge_batch_text(&batch)",
        "inbound.attachments.extend(absorbed_jobs()",
        // On record first: a turn cut short while preparing is reported.
        "services.inflight_journal.record(",
        "inflight_journal::InflightGuard::new(inflight_ticket)",
        // Its controls are up: ⏹ reaches the preparation.
        controls.as_str(),
    ];
    for earlier in order {
        assert!(unit.find(earlier).expect(earlier) < prepared, "{earlier} comes first");
    }
    let called = unit.find(&format!("let result = {}(", "handle_inbound_from")).expect("the agent is called");
    assert!(prepared < called);

    let later = fn_body("async fn dispatch_collected_sessionless(");
    assert_eq!(later.matches(&plain).count(), 0, "a plain call cannot be stopped");
    assert_eq!(later.matches(&stoppable).count(), 1);
    assert_eq!(later.matches(&controls).count(), 1);
    let prepared = later
        .find(&format!(
            "        {}.await;",
            call("prepare_videos_unless_stopped", "&MediaContext::of(services), &mut inbound.attachments")
        ))
        .expect("a collection prepares its videos");
    for earlier in ["services.inflight_journal.record(", "agent_lock.lock().await", controls.as_str()] {
        assert!(later.find(earlier).expect(earlier) < prepared, "{earlier} comes first");
    }
    let called = later.find(&format!("let outcome = crate::bot::pipeline::{}(", "handle_inbound")).expect("the agent is called");
    assert!(prepared < called);

    // The stoppable form looks at the stop first, and otherwise is the one
    // shared preparation.
    let stopped = fn_body("async fn prepare_videos_unless_stopped(");
    assert!(stopped.contains(&call("crate::bot::turn_control::current", "")));
    let stop = stopped.find(&call("turn.until_cancelled", "")).expect("it waits for ⏹");
    let work = stopped.find(&format!("_ = {} =>", call("prepare_videos", "media, attachments"))).expect("it prepares");
    assert!(stopped.find("biased;").expect("the stop is looked at first") < stop && stop < work);

    // The lines travel beside the video and are read where the files are listed.
    let source = include_str!("../teloxide_runner.rs").split("#[cfg(test)]").next().unwrap();
    assert!(!source.contains(&format!("{}(", "with_attachment_notes")));
    let listed = include_str!("../pipeline.rs");
    let at = listed.find("pub fn format_attachments_hint(").unwrap();
    let hint = &listed[at..at + listed[at..].find("\n}\n").unwrap()];
    assert!(hint.contains(&call("video_digest::saved_notes", "p")));
}

/// The one helper prepares every video with the tools and settings of the
/// running service, honours the switch and the turn's time, transcribes the
/// soundtrack only when voice input is on, and keeps the lines it made.
#[test]
fn the_shared_helper_honours_the_settings() {
    let all = fn_body("async fn prepare_videos(");
    assert!(all.contains("if !media.video.digest {\n        return;"));
    assert!(all.contains(&call("video_digest::is_video_path", "&path")));
    assert!(all.contains("started.elapsed() >= media.limits.turn"));
    assert!(all.contains("keep_video_notes(&path, &[crate::bot::video_digest::out_of_time_note(&path)]);"));
    assert!(all.contains(&call("prepare_video", "media, &path, &mut prepared")));
    let one = fn_body("async fn prepare_video(");
    assert!(one.contains("let mut spec = media.video.clone();"));
    assert!(one.contains("if media.voice.stt == crate::config::schema::SttMode::Off {\n        spec.transcript_minutes = 0;"));
    assert!(one.contains(&call("video_digest::digest", "video, &spec, media.tools.as_ref(), media.limits")));
    assert!(one.contains("paths.extend(digest.sheets);"));
    assert!(one.contains("let mut lines = vec![digest.note];"));
    assert!(one.contains("if digest.sound_lost {"));
    assert!(one.contains(&call("voice::transcribe", "media.voice, media.data_dir, &sound")));
    assert!(one.contains(&call("keep_video_notes", "video, &lines")));
    let kept = fn_body("fn keep_video_notes(");
    assert!(kept.contains(&call("video_digest::save_notes", "video, lines")));
    let of = fn_body("fn of(services: &'a BotServices) -> Self {");
    assert!(of.contains("video: &services.video,"));
    assert!(of.contains(&call("video_digest::Tools::detect", "")));
}

// --- ⏹ reaches the preparation of a turn's videos. ---

/// Whether process `pid` is still at work. One that was killed and is only
/// waiting to be collected is not.
fn still_running(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).ok().is_some_and(|stat| {
        let state = stat[stat.rfind(')').map_or(0, |at| at + 1)..].trim_start().chars().next();
        state.is_some_and(|state| state != 'Z' && state != 'X')
    })
}

/// Prepare the one clip in `folder` the way a turn does, with video tools
/// that hang in the step `hang` describes (a `case` arm that writes its
/// process id to `{pid}` and never returns), and press ⏹ once that step is
/// running. Returns the clip and the turn's files afterwards.
async fn stopped_while_preparing(
    data: &std::path::Path,
    folder: &str,
    voice: &crate::config::schema::VoiceSpec,
    hang: &str,
) -> (std::path::PathBuf, Vec<std::path::PathBuf>) {
    use crate::bot::turn_control::{CURRENT, Control};
    use crate::bot::video_digest::tests::{PROBE, stand_in_tools};
    let toolbox = tempfile::tempdir().unwrap();
    let pid_file = toolbox.path().join("pid");
    let behaviour = format!("case \"$*\" in {} esac", hang.replace("{pid}", &pid_file.display().to_string()));
    let tools = stand_in_tools(toolbox.path(), PROBE, &behaviour);
    let clip = fresh_clip(data, folder);
    let spec = crate::config::schema::VideoSpec::default();
    let context = media(data, voice, &spec, Some(tools));
    let turn = Control::new();
    let mut files = vec![clip.clone()];
    let press = async {
        let tool = loop {
            let written = std::fs::read_to_string(&pid_file).ok().and_then(|pid| pid.trim().parse::<u32>().ok());
            if let Some(pid) = written {
                break pid;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert!(still_running(tool), "the step is at work when ⏹ is pressed");
        turn.cancel();
        tool
    };
    let work = CURRENT.scope(turn.clone(), super::prepare_videos_unless_stopped(&context, &mut files));
    let ((), tool) = tokio::time::timeout(std::time::Duration::from_secs(20), async { tokio::join!(work, press) })
        .await
        .expect("⏹ ends the preparation; left alone the step would take a minute");
    // Killed along with the wait for it, not left to finish.
    for _ in 0..500 {
        if !still_running(tool) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(!still_running(tool), "the tool outlived the turn it was working for");
    (clip, files)
}

/// ⏹ pressed while frames are being taken: the preparation ends there, the
/// tool is gone, and the turn keeps the files it came with — it goes on to
/// its stop, and nothing half made is handed to anyone.
#[tokio::test]
async fn stopping_the_turn_stops_the_frames_being_taken() {
    let data = tempfile::tempdir().unwrap();
    let hang = "*sheet-%d.jpg) echo $$ > '{pid}'; exec sleep 60 ;;";
    let (clip, files) = stopped_while_preparing(data.path(), "63", &voice_off(), hang).await;
    assert_eq!(files, vec![clip.clone()], "the turn keeps the files it came with");
    assert_eq!(lines_about(&clip), "", "nothing was finished, so nothing is said about the video");
}

/// The same while the soundtrack is being taken, the step before it is
/// transcribed: what was written of the soundtrack is removed, and the sheets
/// that were already made are not handed over by a turn that was stopped.
#[tokio::test]
async fn stopping_the_turn_stops_the_soundtrack_being_taken_and_removes_it() {
    let data = tempfile::tempdir().unwrap();
    // Voice input on, so the soundtrack is wanted.
    let voice = crate::config::schema::VoiceSpec {
        venv: Some(data.path().join("no-such-venv")),
        ..Default::default()
    };
    let hang = "*sound.wav) for last; do :; done; printf partial > \"$last\"; echo $$ > '{pid}'; exec sleep 60 ;;";
    let (clip, files) = stopped_while_preparing(data.path(), "64", &voice, hang).await;
    assert_eq!(files, vec![clip.clone()], "the turn keeps the files it came with");
    assert!(clip.with_file_name("file_7-sheet-1.jpg").exists(), "the frames had been taken");
    assert!(!clip.with_file_name("file_7-sound.wav").exists(), "what was written of the soundtrack is removed");
    assert_eq!(lines_about(&clip), "");
}

/// A turn nobody stops gets its videos prepared, and so does a call with no
/// turn around it.
#[tokio::test]
async fn a_turn_that_is_not_stopped_gets_its_videos_prepared() {
    use crate::bot::turn_control::{CURRENT, Control};
    use crate::bot::video_digest::tests::{PROBE, stand_in_tools};
    let data = tempfile::tempdir().unwrap();
    let toolbox = tempfile::tempdir().unwrap();
    let tools = stand_in_tools(toolbox.path(), PROBE, "");
    let (voice, spec) = (voice_off(), crate::config::schema::VideoSpec::default());
    let context = media(data.path(), &voice, &spec, Some(tools));

    let clip = fresh_clip(data.path(), "65");
    let mut files = vec![clip.clone()];
    CURRENT.scope(Control::new(), super::prepare_videos_unless_stopped(&context, &mut files)).await;
    assert_eq!(files.len(), 3, "the video and its two sheets: {files:?}");
    assert!(lines_about(&clip).contains("附 2 張拼圖共 16 格"), "{}", lines_about(&clip));

    let alone = fresh_clip(data.path(), "66");
    let mut files = vec![alone.clone()];
    super::prepare_videos_unless_stopped(&context, &mut files).await;
    assert_eq!(files.len(), 3, "{files:?}");

    // A turn that was stopped before it got here prepares nothing.
    let stopped = Control::new();
    stopped.cancel();
    let late = fresh_clip(data.path(), "67");
    let mut files = vec![late.clone()];
    CURRENT.scope(stopped, super::prepare_videos_unless_stopped(&context, &mut files)).await;
    assert_eq!(files, vec![late.clone()]);
    assert_eq!(lines_about(&late), "");
}

/// What stopping relies on: every program the preparation starts — the video
/// tools, the transcriber and the decoder that feeds it — is killed when the
/// wait for it is dropped.
#[test]
fn every_program_the_preparation_starts_dies_with_the_wait_for_it() {
    let killed = format!(".{}(true)", "kill_on_drop");
    let started = format!(".{}()", "spawn");
    let before_start = |source: &'static str, from: &str| -> &'static str {
        let source = source.split("#[cfg(test)]").next().unwrap();
        let rest = &source[source.find(from).unwrap_or_else(|| panic!("{from} must exist"))..];
        &rest[..rest.find(&started).unwrap_or_else(|| panic!("{from} starts a program"))]
    };
    let tools = include_str!("../video_digest.rs");
    assert_eq!(
        tools.split("#[cfg(test)]").next().unwrap().matches(&started).count(),
        1,
        "one place starts the video tools"
    );
    assert!(before_start(tools, "async fn run(").contains(&killed));
    assert!(before_start(include_str!("../voice.rs"), "async fn transcribe_input(").contains(&killed));
    assert!(before_start(include_str!("../voice/pcm.rs"), "Self::File { path, decoder } => {").contains(&killed));

    // The soundtrack file goes with the step that wanted it.
    let one = fn_body("async fn prepare_video(");
    let kept_until_done = one
        .find(&format!("ScratchFile({})", call("crate::bot::video_digest::soundtrack_path", "video")))
        .expect("the soundtrack file is removed when the video is done with");
    assert!(kept_until_done < one.find(&call("video_digest::digest", "video, &spec, media.tools.as_ref(), media.limits")).unwrap());
    assert!(!one.contains(&format!("{}(&sound)", "remove_file")), "removed in one place");
}

// --- A collection sent without a message is on record until it has ended. ---

fn collection(message_id: i32) -> crate::bot::multimsg::Session {
    let now = chrono::Utc::now();
    crate::bot::multimsg::Session {
        lane: 22,
        mode: crate::bot::multimsg::Mode::Explicit,
        chat_id: 22,
        thread_id: None,
        user_id: 22,
        started_at: now,
        last_activity: now,
        prompt_message_id: None,
        messages: vec![crate::bot::multimsg::CollectedMessage {
            message_id,
            text: "collected words".into(),
            attachment_file_ids: Vec::new(),
            received_at: now,
            edited_at: 0,
        }],
    }
}

/// A collection sent by the timer has no file of its own any more. From the
/// moment it is sent it is on record as in flight — also while it waits for
/// the lane — so a restart leaves something to report; and once it has ended
/// nothing is left that the next start would report as lost.
#[tokio::test]
async fn a_collection_sent_without_a_message_is_on_record_until_it_has_ended() {
    let api = Api::start().await;
    let tg = api.bot();
    let (services, _data) = super::handler_container_tests::smoke_services(&tg);
    let session = collection(81);
    let journal = services.inflight_journal.clone();

    // The lane is busy, so the collection waits its turn.
    let lane = super::thread_lock(&services, session.lane).await;
    let ahead = lane.lock().await;
    let waiting = tokio::spawn({
        let (tg, services, session) = (tg.clone(), services.clone(), session.clone());
        async move {
            super::dispatch_collected_sessionless(&tg, &services, &session, "collected words".into(), Vec::new()).await;
        }
    });
    let mut queued = Vec::new();
    for _ in 0..5 {
        queued = api.calls_when("sendmessage", 1).await;
        if !queued.is_empty() {
            break;
        }
    }
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert!(queued[0]["text"].as_str().unwrap().contains("排隊中"), "it says it is waiting: {queued:?}");
    let recorded = journal.scan();
    assert_eq!(recorded.len(), 1, "on record while it waits");
    let entry = &recorded[0];
    assert_eq!((entry.chat_id, entry.thread_id, entry.message_id), (22, None, 81));
    assert_eq!((entry.source_role.as_str(), entry.text.as_str(), entry.agent.as_deref()), ("smoke", "collected words", None));

    // A restart takes the turn down where it stands. The record is what is
    // left, and it is what the next start reports.
    waiting.abort();
    let _ = waiting.await;
    let left = journal.scan();
    assert_eq!(left.len(), 1, "the record outlives the turn");
    assert!(crate::bot::inflight_journal::describe_lost_turns(&left).contains("collected words"));

    // Sent with the lane free, the turn runs to its end — with no agent
    // loaded, a failure its sender is told about — and nothing stays on
    // record to be reported as lost.
    journal.clear().unwrap();
    drop(ahead);
    super::dispatch_collected_sessionless(&tg, &services, &session, "collected words".into(), Vec::new()).await;
    assert!(journal.scan().is_empty(), "a turn that ended is not reported as lost");
    let told = api.calls("sendmessage");
    assert!(
        told.iter().any(|sent| {
            sent["reply_to_message_id"] == 81 && sent["text"].as_str().is_some_and(|text| text.contains("fallback agent"))
        }),
        "its sender was told why: {told:?}"
    );
}

/// The record goes when the turn has ended as far as its sender can tell: any
/// outcome the pipeline returned, or a failure that reached the screen. A
/// failure nobody was shown stays, and the next start reports it.
#[test]
fn a_collected_turn_stays_on_record_only_when_its_failure_was_not_shown() {
    use super::collected_turn_concluded as concluded;
    assert!(concluded(true, 0, false), "an outcome, whatever was sent");
    assert!(concluded(true, 2, true));
    assert!(concluded(false, 1, false), "a failure said in a notice");
    assert!(concluded(false, 0, true), "a failure said on the status card");
    assert!(!concluded(false, 0, false), "a failure nobody was shown");

    // The call sites: recorded before anything can take long, cleared only on
    // what the delivery reports.
    let later = fn_body("async fn dispatch_collected_sessionless(");
    let recorded = later.find("services.inflight_journal.record(").expect("the collection is put on record");
    assert_eq!(later.matches("services.inflight_journal.record(").count(), 1);
    assert!(later.contains("let mut on_record = crate::bot::inflight_journal::InflightGuard::new("));
    let (fetched, queued) = (format!("{}(", "fetch_inbound_attachments"), format!("{}(", "thread_lock"));
    for after in [fetched.as_str(), queued.as_str(), "agent_lock.lock().await"] {
        assert!(recorded < later.find(after).expect(after), "{after} comes after the record");
    }
    assert!(later.contains("message_id: anchor,") && later.contains("Some(session.user_id),"));
    let delivered = later
        .find(&format!("let concluded =\n        {}(", "deliver_sessionless_outcome"))
        .expect("the delivery says whether the turn has ended");
    let cleared = later.find("if concluded {\n        on_record.succeeded();").expect("cleared on that, and only on that");
    assert!(delivered < cleared);
    assert_eq!(later.matches(&format!("on_record.{}()", "succeeded")).count(), 1);

    let delivery = fn_body("async fn deliver_sessionless_outcome(");
    assert!(delivery.contains("let ending_shown = status.finish(ending.after_delivery(sent < planned.len())).await;"));
    assert!(delivery.contains(&call("collected_turn_concluded", "outcome.is_ok(), sent, ending_shown")));
    assert!(delivery.contains("Ok(PipelineDecision::UnknownChat { .. }) => return true,"));
    assert_eq!(delivery.matches("return").count(), 1, "every other way out goes through the decision");
}

/// The next start reports what is on record before anything can put a new
/// collection there: the report is made before the bot starts taking
/// messages, and the timer that sends collections starts with the bot.
#[test]
fn the_start_reports_lost_turns_before_any_collection_can_be_sent() {
    let main = include_str!("../../main.rs");
    let reported = main.find("journal_for_sweep.scan()").expect("the start reads the record");
    let forgotten = main.find("journal_for_sweep.clear()").expect("and clears what it reported");
    let serving = main.find(&format!("{}(bot, services, resumed).await", "run_teloxide")).expect("the bot starts");
    assert!(reported < forgotten && forgotten < serving);

    let runner = include_str!("../teloxide_runner.rs").split("#[cfg(test)]").next().unwrap();
    let serve = runner.find("pub async fn run_teloxide").expect("the bot's entry point");
    let timer = runner.find("multimsg.expired(").expect("the timer that sends collections");
    assert!(serve < timer, "the timer starts with the bot");
    assert_eq!(runner.matches("multimsg.expired(").count(), 1);
}
