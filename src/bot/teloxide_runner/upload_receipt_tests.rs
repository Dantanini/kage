#![cfg(test)]
//! Exercise document delivery at the HTTP and retry boundaries.
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hyper::{Body, Request, Response, StatusCode, body::HttpBody, service::service_fn};
use teloxide::types::ChatId;
use tokio::net::TcpListener;

use crate::bot::{outbound::Tg, tg_outbox::TgOutbox};

const OK: &str = r#"{"ok":true,"result":{"message_id":73,"date":1,"chat":{"id":42,"type":"private","first_name":"Test"},"text":"received"}}"#;
const BAD: &str = r#"{"ok":false,"error_code":400,"description":"Bad Request: chat not found"}"#;

#[derive(Clone, Copy)]
pub(crate) enum Reply {
    Ok,
    Slow,
    Stall,
    Drop,
    Refuse,
    Invalid,
    Wait,
    Flood,
}

#[derive(Default)]
struct Requests {
    docs: usize,
    complete: usize,
    notices: Vec<serde_json::Value>,
}

pub(crate) struct Api {
    pub url: String,
    requests: Arc<Mutex<Requests>>,
}

impl Api {
    pub async fn start(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Requests::default()));
        let seen = requests.clone();
        let replies = Arc::new(replies);
        tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let seen = seen.clone();
                let replies = replies.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req| answer(req, replies.clone(), seen.clone()));
                    let _ = hyper::server::conn::Http::new()
                        .http1_only(true)
                        .serve_connection(socket, service)
                        .await;
                });
            }
        });
        Self { url, requests }
    }

    pub fn bot(&self) -> Tg {
        self.bot_with_timeout(Duration::from_secs(17))
    }

    fn bot_with_timeout(&self, timeout: Duration) -> Tg {
        let main = teloxide::net::default_reqwest_settings()
            .timeout(timeout)
            .build()
            .unwrap();
        Tg::new(teloxide::Bot::with_client("123:test", main).set_api_url(self.url.parse().unwrap()))
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        let r = self.requests.lock().unwrap();
        (r.docs, r.complete, r.notices.len())
    }

    pub(crate) fn notice(&self, text: &str) {
        let r = self.requests.lock().unwrap();
        assert_eq!(r.notices.len(), 1, "expected one notice");
        let msg = &r.notices[0];
        assert_eq!(msg["chat_id"], 42);
        assert_eq!(msg["message_thread_id"], 7);
        assert_eq!(msg["text"], text);
    }
}

async fn answer(
    req: Request<Body>,
    replies: Arc<Vec<Reply>>,
    seen: Arc<Mutex<Requests>>,
) -> Result<Response<Body>, std::io::Error> {
    let method = req.uri().path().to_ascii_lowercase();
    let mut body = req.into_body();
    let (status, response) = if method == "/bot123:test/senddocument" {
        let reply = {
            let mut r = seen.lock().unwrap();
            r.docs += 1;
            replies
                .get(r.docs - 1)
                .copied()
                .expect("unexpected document retry")
        };
        let mut size = 0;
        let mut prefix = Vec::new();
        while let Some(chunk) = body.data().await {
            let chunk = chunk.map_err(std::io::Error::other)?;
            prefix.extend_from_slice(&chunk[..chunk.len().min(4096 - prefix.len())]);
            if matches!(reply, Reply::Stall) {
                std::future::pending::<Infallible>().await;
            }
            let previous = size;
            size += chunk.len();
            if matches!(reply, Reply::Slow) && size / 65536 > previous / 65536 {
                tokio::time::sleep(Duration::from_millis(7)).await;
            }
        }
        assert!(String::from_utf8_lossy(&prefix).contains("filename=\"sample.bin\""));
        seen.lock().unwrap().complete += 1;
        match reply {
            Reply::Drop => return Err(std::io::Error::other("receipt lost")),
            Reply::Wait => std::future::pending().await,
            Reply::Refuse => (StatusCode::BAD_REQUEST, BAD),
            Reply::Invalid => (StatusCode::OK, "invalid"),
            Reply::Flood => (
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":120}}"#,
            ),
            _ => (StatusCode::OK, OK),
        }
    } else {
        assert_eq!(method, "/bot123:test/sendmessage");
        let bytes = hyper::body::to_bytes(body)
            .await
            .map_err(std::io::Error::other)?;
        seen.lock()
            .unwrap()
            .notices
            .push(serde_json::from_slice(&bytes).unwrap());
        (StatusCode::OK, OK)
    };
    Ok(Response::builder()
        .status(status)
        .body(Body::from(response))
        .unwrap())
}

pub fn file(dir: &Path, bytes: u64) -> PathBuf {
    let path = dir.join("sample.bin");
    std::fs::File::create(&path)
        .unwrap()
        .set_len(bytes)
        .unwrap();
    path
}

fn global_outbox() -> &'static TgOutbox {
    crate::bot::tg_outbox::install_global(
        &std::env::temp_dir().join(format!("kage-park-test-{}", std::process::id())),
    );
    crate::bot::tg_outbox::global().unwrap()
}

#[tokio::test]
async fn progressing_upload_outlives_main_client_timeout() {
    let api = Api::start(vec![Reply::Slow]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = file(dir.path(), 4 * 1024 * 1024);
    let old_limit = Duration::from_millis(80);
    let start = tokio::time::Instant::now();
    let result = api
        .bot_with_timeout(old_limit)
        .send_document(ChatId(42), &path, None, None, None)
        .await;
    assert!(
        matches!(result, crate::bot::outbound::DocumentOutcome::Delivered(ref msg) if msg.id.0 == 73),
        "expected delivery receipt: {result:?}"
    );
    assert!(start.elapsed() > old_limit);
    assert_eq!(api.counts(), (1, 1, 0));
}

#[tokio::test]
async fn interactive_refusal_parks_the_document() {
    let api = Api::start(vec![Reply::Refuse]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = file(dir.path(), 4096);
    let outbox = global_outbox();
    super::send_outbound_attachments(
        &api.bot(),
        42,
        Some(7),
        Some(3),
        std::slice::from_ref(&path),
    )
    .await;
    let (id, entry) = outbox
        .pending()
        .into_iter()
        .find(|(_, e)| e.document.as_ref() == Some(&path))
        .expect("interactive attachment was not parked");
    assert_eq!((entry.chat_id, entry.thread_id), (42, Some(7)));
    assert_eq!(api.counts(), (1, 1, 0));
    outbox.clear(&id);
}

#[tokio::test]
async fn lost_receipt_posts_one_notice_without_parking() {
    let api = Api::start(vec![Reply::Drop]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = file(dir.path(), 1024);
    let outbox = global_outbox();
    super::send_outbound_attachments(&api.bot(), 42, Some(7), None, std::slice::from_ref(&path))
        .await;
    assert!(
        outbox
            .pending()
            .iter()
            .all(|(_, e)| e.document.as_ref() != Some(&path)),
        "unknown upload was parked"
    );
    api.notice("「sample.bin」可能已經送到了，但沒收到 Telegram 的回條，所以沒有自動重寄；沒看到再說一聲。");
    assert_eq!(api.counts(), (1, 1, 1));
}

#[test]
fn every_document_send_classifies_the_receipt() {
    let mut stack = vec![PathBuf::from("src")];
    let needle = [".send_", "document("].concat();
    let mut count = 0;
    while let Some(path) = stack.pop() {
        if path.is_dir() {
            stack.extend(std::fs::read_dir(path).unwrap().map(|e| e.unwrap().path()));
            continue;
        }
        if path.extension().is_none_or(|x| x != "rs") {
            continue;
        }
        let src = std::fs::read_to_string(&path).unwrap();
        let code = src
            .split(&["#![cfg", "(test)]"].concat())
            .next()
            .unwrap()
            .split(&["#[cfg", "(test)]"].concat())
            .next()
            .unwrap()
            .lines()
            .map(|line| line.split("//").next().unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        for (at, _) in code.match_indices(&needle) {
            if path.ends_with("bot/outbound.rs") && code[..at].ends_with("self.upload_bot") {
                continue;
            }
            let after = code[at..]
                .split_once(".await")
                .expect("send must be awaited")
                .1
                .trim_start();
            assert!(
                after.starts_with('{'),
                "{}: match the upload outcome",
                path.display()
            );
            let mut depth = 0;
            let end = after
                .char_indices()
                .find_map(|(i, c)| {
                    match c {
                        '{' => depth += 1,
                        '}' => depth -= 1,
                        _ => {}
                    }
                    (depth == 0).then_some(i)
                })
                .expect("complete outcome match");
            for variant in ["Delivered", "NotDelivered", "Unknown"] {
                assert!(
                    after[..end].contains(&["DocumentOutcome::", variant].concat()),
                    "{}: missing {variant} arm",
                    path.display()
                );
            }
            count += 1;
        }
    }
    assert!(count >= 7);
}

#[tokio::test]
async fn api_refusal_after_complete_body_is_not_delivered() {
    use crate::bot::outbound::DocumentOutcome;
    let api = Api::start(vec![Reply::Refuse]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = file(dir.path(), 8192);
    let outcome = api
        .bot()
        .send_document(ChatId(42), &path, None, Some(7), None)
        .await;
    assert!(matches!(
        outcome,
        DocumentOutcome::NotDelivered(teloxide::RequestError::Api(_))
    ));
    assert_eq!(api.counts(), (1, 1, 0));
}

#[tokio::test]
async fn invalid_or_expired_receipt_is_unknown() {
    use crate::bot::outbound::DocumentOutcome;
    for reply in [Reply::Invalid, Reply::Wait] {
        let api = Api::start(vec![reply]).await;
        let dir = tempfile::tempdir().unwrap();
        let path = file(dir.path(), 0);
        let bot = api
            .bot()
            .with_upload_limits(Duration::from_secs(2), Duration::from_millis(150));
        let outcome = tokio::time::timeout(
            Duration::from_secs(4),
            bot.send_document(ChatId(42), &path, None, Some(7), None),
        )
        .await
        .unwrap();
        assert!(matches!(outcome, DocumentOutcome::Unknown));
        assert_eq!(api.counts(), (1, 1, 0));
    }
}

#[tokio::test]
async fn outbox_drops_unknown_or_exhausted_documents_and_notifies_once() {
    use crate::bot::tg_outbox::MAX_ATTEMPTS;
    for (reply, notice) in [
        (Reply::Drop, "「sample.bin」可能已經送到了，但沒收到 Telegram 的回條，所以沒有自動重寄；沒看到再說一聲。".to_owned()),
        (Reply::Refuse, format!("「sample.bin」傳不出去，試了 {} 次。", MAX_ATTEMPTS + 1)),
    ] {
        let api = Api::start(vec![reply]).await;
        let dir = tempfile::tempdir().unwrap();
        let path = file(dir.path(), 12);
        let ob = TgOutbox::new(dir.path());
        ob.record_document(42, Some(7), &path, &std::io::Error::other("unavailable").into());
        let (id, mut entry) = ob.pending().pop().unwrap();
        entry.attempts = MAX_ATTEMPTS - 1;
        ob.record(&entry);
        let bot = api.bot();
        ob.drain(&bot).await;
        ob.drain(&bot).await;
        assert!(ob.pending().is_empty(), "{id} still pending");
        api.notice(&notice);
        assert_eq!(api.counts(), (1, 1, 1));
    }
}

#[tokio::test]
async fn outbox_waits_for_telegram_retry_after_across_restart() {
    let api = Api::start(vec![Reply::Flood]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = file(dir.path(), 31);
    let ob = TgOutbox::new(dir.path());
    ob.record_document(
        42,
        Some(7),
        &path,
        &std::io::Error::other("unavailable").into(),
    );
    let bot = api.bot();
    ob.drain(&bot).await;
    let restored = TgOutbox::new(dir.path());
    let pending = restored.pending();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].1.retry_at.unwrap() > chrono::Utc::now() + chrono::Duration::seconds(115));
    restored.drain(&bot).await;
    assert_eq!(api.counts(), (1, 1, 0));
}

#[tokio::test]
async fn relay_keeps_unknown_file_terminal_across_recovery() {
    use crate::bot::{
        relay_delivery::{Telegram, deliver},
        relay_tasks::{Origin, Stage, Store, Task},
    };
    let dir = tempfile::tempdir().unwrap();
    let path = file(dir.path(), 80);
    let origin = Origin {
        chat_id: 42,
        thread_id: Some(7),
        message_id: 12,
        user_id: None,
        role: "reader".into(),
        requester: "writer".into(),
        question: "report".into(),
    };
    let mut task = Task::new(origin, String::new(), vec![], 0);
    task.prepare(vec!["reply".into()], vec![path.clone(), path]);
    task.confirm_text(18);
    let store = Store::new(dir.path());
    let api = Api::start(vec![Reply::Drop, Reply::Ok]).await;
    let bot = api.bot();
    deliver(&store, &mut task, &Telegram(&bot)).await.unwrap();
    let restored = store.load(&task.origin.id()).unwrap().unwrap();
    assert_eq!(restored.file_receipts, [None, Some(73)]);
    assert_eq!(restored.stage, Stage::Parked);
    assert!(store.pending().is_empty());
    api.notice("「sample.bin」可能已經送到了，但沒收到 Telegram 的回條，所以沒有自動重寄；沒看到再說一聲。");
    assert_eq!(api.counts(), (2, 2, 1));
}

#[tokio::test]
async fn interrupted_outbox_upload_warns_without_sending_again() {
    let api = Api::start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = file(dir.path(), 8);
    let outbox = TgOutbox::new(dir.path());
    outbox.record_document(
        42,
        Some(7),
        &path,
        &std::io::Error::other("unavailable").into(),
    );
    let (id, mut entry) = outbox.pending().pop().unwrap();
    entry.uploading = true;
    assert!(outbox.save(&id, &entry));
    let restored = TgOutbox::new(dir.path());
    restored.drain(&api.bot()).await;
    assert!(restored.pending().is_empty());
    api.notice("「sample.bin」可能已經送到了，但沒收到 Telegram 的回條，所以沒有自動重寄；沒看到再說一聲。");
    assert_eq!(api.counts(), (0, 0, 1));
}

#[tokio::test]
async fn unreadable_upload_is_not_delivered() {
    use crate::bot::outbound::DocumentOutcome;
    let api = Api::start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let bot = api.bot();
    let missing = dir.path().join("missing.bin");
    for path in [missing.as_path(), dir.path()] {
        let outcome = bot.send_document(ChatId(42), path, None, None, None).await;
        assert!(matches!(
            outcome,
            DocumentOutcome::NotDelivered(teloxide::RequestError::Io(_))
        ));
    }
    assert_eq!(api.counts(), (0, 0, 0));
}
