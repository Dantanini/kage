//! Gateway tests against a fake Live server on 127.0.0.1:0.

use super::*;

use std::pin::Pin;
use std::sync::Mutex as StdMutex;
use std::task::{Context, Poll};

use tokio_tungstenite::tungstenite::handshake::server::{Request as HsRequest, Response as HsResponse};

const OWNER: &str = "owner@example.com";
const MEMBER: &str = "member@example.com";

fn roles() -> HashMap<String, RoleSpec> {
    let mut roles = HashMap::new();
    roles.insert("owner".to_string(), RoleSpec { chat_id: 1, full_access: true, ..Default::default() });
    roles.insert(
        "member".to_string(),
        RoleSpec { chat_id: 1, user_id: Some(2), full_access: false, ..Default::default() },
    );
    roles
}

/// Owner and a non-owner member listed. Validation refuses the member; the
/// gateway must refuse it as well, on its own.
fn settings() -> Settings {
    let mut settings = Settings { enabled: true, ..Default::default() };
    settings.allowed_logins.insert(OWNER.into(), "owner".into());
    settings.allowed_logins.insert(MEMBER.into(), "member".into());
    settings
}

fn contract_model() -> &'static str {
    match Vendor::Gemini.realtime_voice() {
        RealtimeVoice::GeminiLive { default_model } => default_model,
        RealtimeVoice::NotApplicable(reason) => panic!("Gemini 的即時語音契約被拿掉了：{reason}"),
    }
}

// ── fake Live server ────────────────────────────────────────────────────

#[derive(Default)]
struct FakeConn {
    api_key: Option<String>,
    received: Vec<Value>,
    outbox: Option<tokio::sync::mpsc::UnboundedSender<Option<String>>>,
}

/// Answers `setup` with `setupComplete`, records everything it receives per
/// connection, and sends whatever a test queues.
struct FakeLive {
    addr: SocketAddr,
    conns: Arc<StdMutex<Vec<FakeConn>>>,
}

impl FakeLive {
    async fn start() -> Self {
        Self::start_with(usize::MAX, usize::MAX, Duration::ZERO).await
    }

    /// Connections from number `stall_from` on (0-based) are accepted but
    /// never answered — a model that does not come back.
    async fn start_stalling_from(stall_from: usize) -> Self {
        Self::start_with(stall_from, usize::MAX, Duration::ZERO).await
    }

    /// Connections from number `slow_from` on answer after `delay`.
    async fn start_slow_from(slow_from: usize, delay: Duration) -> Self {
        Self::start_with(usize::MAX, slow_from, delay).await
    }

    async fn start_with(stall_from: usize, slow_from: usize, delay: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let conns: Arc<StdMutex<Vec<FakeConn>>> = Arc::default();
        let shared = conns.clone();
        tokio::spawn(async move {
            let mut accepted = 0usize;
            while let Ok((stream, _)) = listener.accept().await {
                accepted += 1;
                if accepted > stall_from {
                    tokio::spawn(async move {
                        let _held = stream;
                        tokio::time::sleep(Duration::from_secs(60)).await;
                    });
                    continue;
                }
                let shared = shared.clone();
                let wait = if accepted > slow_from { delay } else { Duration::ZERO };
                tokio::spawn(async move {
                    tokio::time::sleep(wait).await;
                    let key = Arc::new(StdMutex::new(None));
                    let seen = key.clone();
                    let callback = move |req: &HsRequest, resp: HsResponse| {
                        *seen.lock().unwrap() = req
                            .headers()
                            .get("x-goog-api-key")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        Ok(resp)
                    };
                    let Ok(socket) = tokio_tungstenite::accept_hdr_async(stream, callback).await else {
                        return;
                    };
                    let (mut tx, mut rx) = socket.split();
                    let (outbox, mut queued) = tokio::sync::mpsc::unbounded_channel::<Option<String>>();
                    let index = {
                        let mut all = shared.lock().unwrap();
                        let api_key = key.lock().unwrap().clone();
                        all.push(FakeConn { api_key, received: Vec::new(), outbox: Some(outbox) });
                        all.len() - 1
                    };
                    loop {
                        tokio::select! {
                            incoming = rx.next() => match incoming {
                                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                                Some(Ok(message)) => {
                                    let Some(value) = message_json(&message) else { continue };
                                    let is_setup = value.get("setup").is_some();
                                    shared.lock().unwrap()[index].received.push(value);
                                    if is_setup {
                                        let done = br#"{"setupComplete":{}}"#.to_vec();
                                        let _ = tx.send(Message::Binary(done.into())).await;
                                    }
                                }
                            },
                            out = queued.recv() => match out {
                                Some(Some(json)) => {
                                    let _ = tx.send(Message::Binary(json.into_bytes().into())).await;
                                }
                                _ => {
                                    let _ = tx.send(Message::Close(None)).await;
                                    break;
                                }
                            },
                        }
                    }
                });
            }
        });
        Self { addr, conns }
    }

    fn count(&self) -> usize {
        self.conns.lock().unwrap().len()
    }

    fn received(&self, index: usize) -> Vec<Value> {
        self.conns.lock().unwrap()[index].received.clone()
    }

    fn api_key(&self, index: usize) -> Option<String> {
        self.conns.lock().unwrap()[index].api_key.clone()
    }

    fn send(&self, index: usize, message: Value) {
        let conns = self.conns.lock().unwrap();
        conns[index].outbox.as_ref().unwrap().send(Some(message.to_string())).unwrap();
    }

    fn hang_up(&self, index: usize) {
        let conns = self.conns.lock().unwrap();
        let _ = conns[index].outbox.as_ref().unwrap().send(None);
    }

    fn got_audio(&self, index: usize, base64: &str) -> bool {
        self.count() > index
            && self.received(index).iter().any(|v| {
                v.pointer("/realtimeInput/audio/data").and_then(Value::as_str) == Some(base64)
            })
    }
}

// ── harness ─────────────────────────────────────────────────────────────

struct Harness {
    addr: SocketAddr,
    live: FakeLive,
    dir: tempfile::TempDir,
}

async fn harness() -> Harness {
    harness_with(|_| {}).await
}

async fn harness_with(tweak: impl FnOnce(&mut Gateway)) -> Harness {
    harness_on(FakeLive::start().await, tweak).await
}

async fn harness_on(live: FakeLive, tweak: impl FnOnce(&mut Gateway)) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let mut gateway = Gateway::new(settings(), roles(), dir.path().to_path_buf()).unwrap();
    gateway.upstream_url = format!("ws://{}", live.addr);
    gateway.key = KeySource::Fixed("test-key".into());
    tweak(&mut gateway);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(listener, Arc::new(gateway)));
    Harness { addr, live, dir }
}

type Phone = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Dial the way the page does: same origin as the gateway.
async fn dial(addr: SocketAddr, login: Option<&str>) -> Result<Phone, tungstenite::Error> {
    dial_from(addr, login, Some(&format!("http://{addr}"))).await
}

async fn dial_from(
    addr: SocketAddr,
    login: Option<&str>,
    origin: Option<&str>,
) -> Result<Phone, tungstenite::Error> {
    let mut request = format!("ws://{addr}/ws").into_client_request().unwrap();
    if let Some(login) = login {
        request.headers_mut().insert(LOGIN_HEADER, login.parse().unwrap());
    }
    if let Some(origin) = origin {
        request.headers_mut().insert("origin", origin.parse().unwrap());
    }
    tokio_tungstenite::connect_async(request).await.map(|(socket, _)| socket)
}

fn refused_status(attempt: Result<Phone, tungstenite::Error>) -> u16 {
    match attempt {
        Err(tungstenite::Error::Http(response)) => response.status().as_u16(),
        Err(other) => panic!("預期被 HTTP 拒絕，結果是 {other}"),
        Ok(_) => panic!("應該被拒，卻接通了"),
    }
}

async fn next_json(phone: &mut Phone) -> Value {
    loop {
        let next = tokio::time::timeout(Duration::from_secs(5), phone.next())
            .await
            .expect("5 秒內沒有收到訊息");
        match next {
            Some(Ok(Message::Text(t))) => return serde_json::from_str(t.as_str()).unwrap(),
            Some(Ok(_)) => continue,
            other => panic!("通話斷了：{other:?}"),
        }
    }
}

async fn next_ended(phone: &mut Phone) -> Value {
    loop {
        let message = next_json(phone).await;
        if message["type"] == "ended" {
            return message;
        }
    }
}

async fn next_audio(phone: &mut Phone) -> Vec<u8> {
    loop {
        let next = tokio::time::timeout(Duration::from_secs(5), phone.next())
            .await
            .expect("5 秒內沒有收到聲音");
        match next {
            Some(Ok(Message::Binary(b))) => return b.to_vec(),
            Some(Ok(_)) => continue,
            other => panic!("通話斷了：{other:?}"),
        }
    }
}

async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    for _ in 0..200 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("等不到：{what}");
}

async fn ready_call(h: &Harness) -> Phone {
    let mut phone = dial(h.addr, Some(OWNER)).await.expect("主人應該打得通");
    let ready = next_json(&mut phone).await;
    assert_eq!(ready["type"], "ready", "{ready}");
    phone
}

// ── relay ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_call_relays_audio_both_ways() {
    let h = harness().await;
    let mut phone = ready_call(&h).await;

    let setup = &h.live.received(0)[0]["setup"];
    assert_eq!(setup["model"], format!("models/{}", contract_model()), "模型要來自 vendor 契約");
    assert_eq!(setup["generationConfig"]["responseModalities"][0], "AUDIO");
    assert_eq!(setup["sessionResumption"], json!({}), "第一條線就要開續接");
    assert_eq!(h.live.api_key(0).as_deref(), Some("test-key"), "金鑰走 x-goog-api-key 標頭");

    phone.send(Message::Binary(vec![1u8, 2, 3, 4].into())).await.unwrap();
    eventually("電話的聲音送到模型", || h.live.got_audio(0, "AQIDBA==")).await;
    let chunk = h.live.received(0).into_iter().find(|v| v.get("realtimeInput").is_some()).unwrap();
    assert_eq!(chunk["realtimeInput"]["audio"]["mimeType"], "audio/pcm;rate=16000");

    h.live.send(0, json!({"serverContent": {"modelTurn": {"parts": [
        {"inlineData": {"mimeType": "audio/pcm;rate=24000", "data": "BQYHCA=="}}
    ]}}}));
    assert_eq!(next_audio(&mut phone).await, vec![5u8, 6, 7, 8], "模型的聲音原樣播給電話");

    h.live.send(0, json!({"serverContent": {"interrupted": true}}));
    assert_eq!(next_json(&mut phone).await["type"], "interrupted", "被打斷要叫頁面停播");

    h.live.send(0, json!({"serverContent": {"outputTranscription": {"text": "好的"}}}));
    let words = next_json(&mut phone).await;
    assert_eq!((words["type"].as_str(), words["who"].as_str(), words["text"].as_str()),
               (Some("transcript"), Some("kage"), Some("好的")));
}

#[tokio::test]
async fn hanging_up_ends_the_call() {
    let h = harness().await;
    let mut phone = ready_call(&h).await;
    phone.send(Message::Text(json!({"type": "hangup"}).to_string().into())).await.unwrap();
    let ended = next_json(&mut phone).await;
    assert_eq!((ended["type"].as_str(), ended["reason"].as_str()), (Some("ended"), Some("hangup")));
}

// ── who may call ────────────────────────────────────────────────────────

#[tokio::test]
async fn only_a_listed_owner_login_gets_through() {
    let h = harness().await;
    assert_eq!(refused_status(dial(h.addr, None).await), 403, "沒有 Tailscale 登入");
    assert_eq!(refused_status(dial(h.addr, Some("stranger@example.com")).await), 403, "不在名單");
    assert_eq!(refused_status(dial(h.addr, Some(MEMBER)).await), 403, "在名單但不是主人");
    assert_eq!(h.live.count(), 0, "被拒的通話不准連到模型");

    let mut phone = dial(h.addr, Some("Owner@Example.com")).await.expect("登入名不分大小寫");
    assert_eq!(next_json(&mut phone).await["type"], "ready");
}

#[tokio::test]
async fn another_site_cannot_start_a_call() {
    let h = harness().await;
    let evil = dial_from(h.addr, Some(OWNER), Some("https://evil.example")).await;
    assert_eq!(refused_status(evil), 403, "別的網站借主人的 Tailscale 身分開通話");
    assert_eq!(refused_status(dial_from(h.addr, Some(OWNER), None).await), 403, "沒有 Origin");
    assert_eq!(h.live.count(), 0);
    let mut phone = dial(h.addr, Some(OWNER)).await.expect("同一頁發起的要能接");
    assert_eq!(next_json(&mut phone).await["type"], "ready");
}

#[test]
fn same_origin_accepts_the_proxied_host() {
    let headers = |pairs: &[(&'static str, &str)]| {
        let mut map = header::HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, value.parse().unwrap());
        }
        map
    };
    let proxied = headers(&[
        ("origin", "https://box.tailnet.example"),
        ("host", "127.0.0.1:8790"),
        ("x-forwarded-host", "box.tailnet.example"),
    ]);
    assert!(same_origin(&proxied), "Serve 把 Host 換成本機時看 X-Forwarded-Host");
    let direct = headers(&[("origin", "https://box.tailnet.example"), ("host", "box.tailnet.example")]);
    assert!(same_origin(&direct));
    let other = headers(&[("origin", "https://evil.example"), ("host", "box.tailnet.example")]);
    assert!(!same_origin(&other));
    let sneaky = headers(&[("origin", "https://box.tailnet.example.evil.example"), ("host", "box.tailnet.example")]);
    assert!(!same_origin(&sneaky));
    assert!(!same_origin(&headers(&[("host", "box.tailnet.example")])), "沒有 Origin 不接");
}

#[tokio::test]
async fn the_page_and_status_need_a_login_too() {
    let h = harness().await;
    let http = crate::http::client();
    let page = format!("http://{}/", h.addr);
    assert_eq!(http.get(&page).send().await.unwrap().status().as_u16(), 403);
    let status = format!("http://{}/status", h.addr);
    assert_eq!(http.get(&status).send().await.unwrap().status().as_u16(), 403);

    let ok = http.get(&page).header(LOGIN_HEADER, OWNER).send().await.unwrap();
    assert_eq!(ok.status().as_u16(), 200);
    let html = ok.text().await.unwrap();
    assert!(html.contains("getUserMedia") && html.contains("echoCancellation"));
    assert!(!html.contains("test-key"), "金鑰不進瀏覽器");
}

#[test]
fn the_page_ignores_a_previous_calls_socket() {
    // A socket from a call just hung up can close late; its handlers must not
    // end the next call. Each one checks it is still the current socket.
    let page = include_str!("page.html");
    let current = ["ws === ", "socket"].concat();
    for handler in ["socket.onclose", "socket.onerror", "socket.onmessage", "mic.port.onmessage"] {
        let line = page.lines().find(|l| l.contains(handler)).unwrap_or_else(|| panic!("找不到 {handler}"));
        let body: String = page.lines().skip_while(|l| !l.contains(handler)).take(2).collect();
        assert!(
            line.contains(&current) || body.contains(&["ws !== ", "socket"].concat()),
            "{handler} 沒有確認自己還是這一通"
        );
    }
}

#[test]
fn only_loopback_peers_are_served() {
    for ok in ["127.0.0.1:5000", "[::1]:5000"] {
        assert!(peer_allowed(ok.parse().unwrap()), "{ok}");
    }
    for no in ["100.101.102.103:5000", "192.168.1.20:5000", "0.0.0.0:5000"] {
        assert!(!peer_allowed(no.parse().unwrap()), "{no}");
    }
    // 判斷寫好了不夠，接線的地方要真的用它（切掉測試區、剝註解、needle 執行時拼）。
    let production: String = include_str!("mod.rs")
        .split("#[cfg(test)]\nmod tests")
        .next()
        .unwrap()
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let check = ["if !peer", "_allowed(peer)"].concat();
    assert!(production.contains(&check), "serve() 沒有在交給 hyper 前檢查來源");
}

#[tokio::test]
async fn start_binds_loopback_only() {
    let dir = tempfile::tempdir().unwrap();
    let settings = Settings { port: 0, ..settings() };
    let addr = listen(Gateway::new(settings, roles(), dir.path().into()).unwrap()).await.unwrap();
    assert_eq!(addr.ip(), std::net::IpAddr::from(Ipv4Addr::LOCALHOST));
}

// ── money ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_spent_month_refuses_new_calls() {
    let h = harness().await;
    usage::add(h.dir.path(), &usage::month_now(), usage::Delta { usd: 9.0, ..Default::default() })
        .unwrap();
    assert_eq!(refused_status(dial(h.addr, Some(OWNER)).await), 429);
    assert_eq!(h.live.count(), 0, "額度用完就不連模型");

    let status: Value = crate::http::client()
        .get(format!("http://{}/status", h.addr))
        .header(LOGIN_HEADER, OWNER)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!((status["ok"].as_bool(), status["reason"].as_str()), (Some(false), Some("budget")));
}

#[tokio::test]
async fn an_unreadable_month_refuses_rather_than_spends_blind() {
    let h = harness().await;
    let file = usage::path(h.dir.path(), &usage::month_now());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "not json").unwrap();
    assert_eq!(refused_status(dial(h.addr, Some(OWNER)).await), 503);
    assert_eq!(h.live.count(), 0);
}

#[tokio::test]
async fn usage_reports_are_priced_into_the_month() {
    let h = harness().await;
    let _phone = ready_call(&h).await;
    h.live.send(0, json!({"usageMetadata": {
        "promptTokenCount": 1000,
        "responseTokenCount": 500,
        "promptTokensDetails": [
            {"modality": "AUDIO", "tokenCount": 800},
            {"modality": "TEXT", "tokenCount": 200}
        ],
        "responseTokensDetails": [{"modality": "AUDIO", "tokenCount": 500}]
    }}));
    // 800×3 + 200×0.75 + 500×12 = 8,550 per million tokens
    let month = usage::month_now();
    eventually("用量記進本月", || {
        usage::read(h.dir.path(), &month).is_ok_and(|u| (u.usd - 0.00855).abs() < 1e-9)
    })
    .await;
    assert_eq!(usage::read(h.dir.path(), &month).unwrap().calls, 1);
}

#[cfg(unix)]
#[tokio::test]
async fn spend_that_cannot_be_written_ends_the_call_and_blocks_new_ones() {
    use std::os::unix::fs::PermissionsExt;
    let h = harness().await;
    let month = usage::month_now();
    usage::add(h.dir.path(), &month, usage::Delta { usd: 1.0, ..Default::default() }).unwrap();
    let folder = usage::path(h.dir.path(), &month).parent().unwrap().to_path_buf();
    let mut phone = ready_call(&h).await;
    // Mid-call the folder turns read-only: the month's figure still reads
    // fine, new spend cannot be saved.
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
    h.live.send(0, json!({"usageMetadata": {"responseTokenCount": 1000}})); // US$0.012
    let ended = next_ended(&mut phone).await;
    let blocked = dial(h.addr, Some(OWNER)).await;
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(ended["reason"], "error", "記不下來的花費要讓通話停下：{ended}");
    assert_eq!(refused_status(blocked), 503, "還沒寫進檔的花費在，不接新通話");

    // Once the file can be written again the backlog goes in and calls resume.
    let mut again = dial(h.addr, Some(OWNER)).await.expect("寫得進去之後要能再打");
    assert_eq!(next_json(&mut again).await["type"], "ready");
    let spent = usage::read(h.dir.path(), &month).unwrap().usd;
    assert!((spent - 1.012).abs() < 1e-9, "補寫的花費要進檔：{spent}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_call_whose_start_cannot_be_written_never_reaches_the_model() {
    use std::os::unix::fs::PermissionsExt;
    let h = harness().await;
    let month = usage::month_now();
    usage::add(h.dir.path(), &month, usage::Delta { usd: 1.0, ..Default::default() }).unwrap();
    let folder = usage::path(h.dir.path(), &month).parent().unwrap().to_path_buf();
    // The month reads fine and is under budget, but nothing new can be saved.
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
    let mut phone = dial(h.addr, Some(OWNER)).await.expect("預算還有，閘道先接起來");
    let first = next_json(&mut phone).await;
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!((first["type"].as_str(), first["reason"].as_str()), (Some("ended"), Some("error")), "{first}");
    assert_eq!(h.live.count(), 0, "記不下來就不開付費的線");
}

#[test]
fn cost_prices_each_modality_and_estimates_high_without_rows() {
    let prices = Prices::default();
    let rows = json!({
        "promptTokensDetails": [{"modality": "TEXT", "tokenCount": 1_000_000}],
        "responseTokensDetails": [{"modality": "AUDIO", "tokenCount": 1_000_000}]
    });
    assert!((usage::cost_usd(&rows, &prices) - (0.75 + 12.0)).abs() < 1e-9);
    let totals = json!({"promptTokenCount": 1_000_000, "responseTokenCount": 1_000_000});
    assert!((usage::cost_usd(&totals, &prices) - (3.0 + 12.0)).abs() < 1e-9, "沒有分項就用較貴的價");
    let thinking = json!({"thoughtsTokenCount": 1_000_000});
    assert!((usage::cost_usd(&thinking, &prices) - 12.0).abs() < 1e-9, "思考算輸出");
    // Rows that leave part of the total out: the rest at the dearer rate.
    let short_rows = json!({
        "promptTokenCount": 1_000_000,
        "promptTokensDetails": [{"modality": "TEXT", "tokenCount": 500_000}]
    });
    assert!((usage::cost_usd(&short_rows, &prices) - (0.375 + 1.5)).abs() < 1e-9);
}

// ── time ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_call_ends_at_its_time_limit() {
    let h = harness_with(|g| g.max_call = Duration::from_millis(300)).await;
    let mut phone = ready_call(&h).await;
    let ended = next_json(&mut phone).await;
    assert_eq!((ended["type"].as_str(), ended["reason"].as_str()), (Some("ended"), Some("time_limit")));
}

/// Accepts `left` messages, then never has room again — a phone whose
/// network stalled with the socket buffer full.
struct StuckAfter {
    left: usize,
}

impl Sink<Message> for StuckAfter {
    type Error = tungstenite::Error;
    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if self.left > 0 { Poll::Ready(Ok(())) } else { Poll::Pending }
    }
    fn start_send(mut self: Pin<&mut Self>, _: Message) -> Result<(), Self::Error> {
        self.left -= 1;
        Ok(())
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if self.left > 0 { Poll::Ready(Ok(())) } else { Poll::Pending }
    }
}

#[tokio::test]
async fn hanging_up_on_a_stalled_phone_returns() {
    let dir = tempfile::tempdir().unwrap();
    let mut gateway = Gateway::new(settings(), roles(), dir.path().to_path_buf()).unwrap();
    gateway.send_timeout = Duration::from_millis(200);
    let mut stalled = StuckAfter { left: 0 };
    tokio::time::timeout(Duration::from_secs(2), gateway.hang_up(&mut stalled, &Ok("time_limit")))
        .await
        .expect("對卡住的電話送「結束」不能永遠等下去");
}

#[tokio::test]
async fn a_stalled_phone_cannot_hold_the_call_open() {
    let live = FakeLive::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut gateway = Gateway::new(settings(), roles(), dir.path().to_path_buf()).unwrap();
    gateway.upstream_url = format!("ws://{}", live.addr);
    gateway.key = KeySource::Fixed("test-key".into());
    gateway.send_timeout = Duration::from_millis(200);
    let gateway = Arc::new(gateway);
    let relay = tokio::spawn(async move {
        let mut phone_out = StuckAfter { left: 1 }; // takes "ready", then stalls
        let mut phone_in = futures_util::stream::pending::<Result<Message, tungstenite::Error>>();
        gateway.relay(&mut phone_out, &mut phone_in, &usage::month_now(), &mut Record::new("owner")).await
    });
    eventually("連上模型", || live.count() == 1 && !live.received(0).is_empty()).await;
    live.send(0, json!({"serverContent": {"modelTurn": {"parts": [{"inlineData": {"data": "AQI="}}]}}}));
    let ended = tokio::time::timeout(Duration::from_secs(3), relay)
        .await
        .expect("電話那頭卡住時，通話一直掛不掉")
        .unwrap();
    assert!(ended.is_err(), "卡住要以錯誤結束：{ended:?}");
}

#[test]
fn the_time_limit_comes_from_settings_and_never_passes_fifteen_minutes() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(settings(), roles(), dir.path().to_path_buf()).unwrap();
    assert_eq!(gateway.max_call, Duration::from_secs(15 * 60));
    let short = Settings { max_minutes: 5, ..settings() };
    let gateway = Gateway::new(short, roles(), dir.path().to_path_buf()).unwrap();
    assert_eq!(gateway.max_call, Duration::from_secs(5 * 60));
    let long = Settings { max_minutes: 90, ..settings() };
    let gateway = Gateway::new(long, roles(), dir.path().to_path_buf()).unwrap();
    assert_eq!(gateway.max_call, Duration::from_secs(15 * 60));
}

// ── GoAway and dropped lines ────────────────────────────────────────────

#[tokio::test]
async fn goaway_resumes_from_the_latest_handle_when_the_line_closes() {
    let h = harness().await;
    let mut phone = ready_call(&h).await;
    h.live.send(0, json!({"sessionResumptionUpdate": {"newHandle": "h-1", "resumable": true}}));
    h.live.send(0, json!({"goAway": {"timeLeft": "5s"}}));
    tokio::time::sleep(Duration::from_millis(100)).await; // the handle is in before the caller speaks
    phone.send(Message::Binary(vec![9u8, 9, 9].into())).await.unwrap();
    eventually("GoAway 之後這條線照常用到它關", || h.live.got_audio(0, "CQkJ")).await;
    assert_eq!(h.live.count(), 1, "GoAway 本身不換線");

    h.live.hang_up(0); // the server's planned close
    assert_eq!(next_json(&mut phone).await["type"], "reconnecting");
    assert_eq!(next_json(&mut phone).await["type"], "resumed");
    assert_eq!(h.live.received(1)[0]["setup"]["sessionResumption"]["handle"], "h-1");
    eventually("handle 之後講的話補送給新線", || h.live.got_audio(1, "CQkJ")).await;
    h.live.send(1, json!({"serverContent": {"modelTurn": {"parts": [
        {"inlineData": {"data": "BQYHCA=="}}
    ]}}}));
    assert_eq!(next_audio(&mut phone).await, vec![5u8, 6, 7, 8]);
}

#[tokio::test]
async fn goaway_before_any_handle_never_starts_a_blank_session() {
    let h = harness().await;
    let mut phone = ready_call(&h).await;
    h.live.send(0, json!({"goAway": {"timeLeft": "5s"}}));
    tokio::time::sleep(Duration::from_millis(200)).await;
    h.live.hang_up(0);
    let ended = next_ended(&mut phone).await;
    assert_eq!(ended["reason"], "upstream_closed", "沒有 handle 就結束，不開一條沒有前文的新線");
    assert_eq!(h.live.count(), 1);
}

#[tokio::test]
async fn only_audio_after_the_latest_handle_is_replayed() {
    let h = harness().await;
    let mut phone = ready_call(&h).await;
    phone.send(Message::Binary(vec![4u8, 4, 4].into())).await.unwrap();
    eventually("舊的話送到", || h.live.got_audio(0, "BAQE")).await;
    h.live.send(0, json!({"sessionResumptionUpdate": {"newHandle": "h-2", "resumable": true}}));
    tokio::time::sleep(Duration::from_millis(100)).await;
    phone.send(Message::Binary(vec![3u8, 3, 3].into())).await.unwrap();
    eventually("新的話送到", || h.live.got_audio(0, "AwMD")).await;
    h.live.hang_up(0);
    assert_eq!(next_json(&mut phone).await["type"], "reconnecting");
    assert_eq!(next_json(&mut phone).await["type"], "resumed");
    eventually("handle 之後的話補送", || h.live.got_audio(1, "AwMD")).await;
    assert!(!h.live.got_audio(1, "BAQE"), "handle 之前的話新 session 已經有了，不重送");
}

#[tokio::test]
async fn a_dropped_line_resumes_with_the_latest_handle() {
    let h = harness().await;
    let _phone = ready_call(&h).await;
    h.live.send(0, json!({"sessionResumptionUpdate": {"newHandle": "h-old", "resumable": true}}));
    h.live.send(0, json!({"sessionResumptionUpdate": {"newHandle": "h-new", "resumable": true}}));
    h.live.send(0, json!({"sessionResumptionUpdate": {"newHandle": "h-unusable", "resumable": false}}));
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.live.hang_up(0);
    eventually("斷線後續接", || h.live.count() == 2 && !h.live.received(1).is_empty()).await;
    assert_eq!(h.live.received(1)[0]["setup"]["sessionResumption"]["handle"], "h-new");
}

#[tokio::test]
async fn what_the_caller_says_while_resuming_reaches_the_new_line() {
    let live = FakeLive::start_slow_from(1, Duration::from_millis(500)).await;
    let h = harness_on(live, |_| {}).await;
    let mut phone = ready_call(&h).await;
    h.live.send(0, json!({"sessionResumptionUpdate": {"newHandle": "h-1", "resumable": true}}));
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.live.hang_up(0);
    assert_eq!(next_json(&mut phone).await["type"], "reconnecting", "頁面要知道正在重連");
    phone.send(Message::Binary(vec![7u8, 7, 7].into())).await.unwrap();
    assert_eq!(next_json(&mut phone).await["type"], "resumed");
    eventually("重連期間說的話補送到新線", || h.live.got_audio(1, "BwcH")).await;
}

#[tokio::test]
async fn usage_is_counted_even_when_the_phone_is_gone() {
    let live = FakeLive::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut gateway = Gateway::new(settings(), roles(), dir.path().to_path_buf()).unwrap();
    gateway.upstream_url = format!("ws://{}", live.addr);
    gateway.key = KeySource::Fixed("test-key".into());
    gateway.send_timeout = Duration::from_millis(200);
    let gateway = Arc::new(gateway);
    let month = usage::month_now();
    let relay = {
        let (gateway, month) = (gateway.clone(), month.clone());
        tokio::spawn(async move {
            let mut phone_out = StuckAfter { left: 1 };
            let mut phone_in = futures_util::stream::pending::<Result<Message, tungstenite::Error>>();
            gateway.relay(&mut phone_out, &mut phone_in, &month, &mut Record::new("owner")).await
        })
    };
    eventually("連上模型", || live.count() == 1 && !live.received(0).is_empty()).await;
    live.send(0, json!({
        "serverContent": {"modelTurn": {"parts": [{"inlineData": {"data": "AQI="}}]}},
        "usageMetadata": {"responseTokenCount": 1000}
    }));
    let ended = tokio::time::timeout(Duration::from_secs(3), relay).await.unwrap().unwrap();
    assert!(ended.is_err());
    let spent = usage::read(dir.path(), &month).unwrap().usd;
    assert!((spent - 0.012).abs() < 1e-9, "同一則訊息的用量要先記：{spent}");
}

#[tokio::test]
async fn the_time_limit_holds_while_a_dropped_line_resumes() {
    // The second line never answers; the call must still end on time.
    let live = FakeLive::start_stalling_from(1).await;
    let h = harness_on(live, |g| g.max_call = Duration::from_millis(1500)).await;
    let mut phone = ready_call(&h).await;
    h.live.send(0, json!({"sessionResumptionUpdate": {"newHandle": "h-1", "resumable": true}}));
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.live.hang_up(0);
    let started = tokio::time::Instant::now();
    let ended = next_ended(&mut phone).await;
    assert_eq!(ended["reason"], "time_limit", "{ended}");
    assert!(started.elapsed() < Duration::from_secs(3), "等續接時時限被卡住：{:?}", started.elapsed());
}

#[tokio::test]
async fn a_dropped_line_without_a_handle_ends_the_call() {
    let h = harness().await;
    let mut phone = ready_call(&h).await;
    h.live.hang_up(0);
    let ended = next_json(&mut phone).await;
    assert_eq!(ended["reason"], "upstream_closed");
}

#[test]
fn live_messages_become_events() {
    let message = json!({
        "serverContent": {
            "interrupted": true,
            "modelTurn": {"parts": [{"inlineData": {"data": "AQI="}}, {"text": "ignored"}]},
            "inputTranscription": {"text": "你好"},
            "outputTranscription": {"text": ""}
        },
        "usageMetadata": {"totalTokenCount": 3},
        "sessionResumptionUpdate": {"newHandle": "h", "resumable": true},
        "goAway": {"timeLeft": "1s"}
    });
    assert_eq!(live_events(&message), vec![
        LiveEvent::Interrupted,
        LiveEvent::Audio(vec![1, 2]),
        LiveEvent::Transcript { who: "caller", text: "你好".into() },
        LiveEvent::Usage(json!({"totalTokenCount": 3})),
        LiveEvent::Handle("h".into()),
        LiveEvent::GoAway,
    ]);
    assert!(live_events(&json!({"setupComplete": {}})).is_empty());
}

// ── settings and key ────────────────────────────────────────────────────

#[test]
fn absent_settings_mean_off_and_unknown_fields_are_refused() {
    let off: Settings = serde_yaml::from_str("{}").unwrap();
    assert!(!off.enabled);
    assert_eq!((off.monthly_budget_usd, off.max_minutes), (9.0, 15));
    assert!(serde_yaml::from_str::<Settings>("enabeld: true").is_err(), "拼錯的欄位要擋下");
}

#[test]
fn the_key_comes_from_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.yaml");
    std::fs::write(&file, "security:\n  api_key: k-123\n").unwrap();
    assert_eq!(read_api_key(&file).unwrap(), "k-123");
    std::fs::write(&file, "security: {}\n").unwrap();
    let err = format!("{:#}", read_api_key(&file).unwrap_err());
    assert!(err.contains("security.api_key"), "{err}");
    assert!(read_api_key(&dir.path().join("missing.yaml")).is_err());

    let gateway = Gateway::new(settings(), roles(), dir.path().to_path_buf()).unwrap();
    match &gateway.key {
        KeySource::File(path) => assert!(path.ends_with(".config/gemini-api/config.yaml"), "{path:?}"),
        KeySource::Fixed(_) => panic!("正式設定不該是固定金鑰"),
    }
}

// ── acceptance against the real model (by hand) ────────────────────────

/// One real call through the gateway with one recorded reminder request.
/// Set KAGE_TEST_VENV to the local speech venv. Run by hand:
/// `env -u GEMINI_API_KEY KAGE_VOICE_LIVE_PCM=<16 kHz PCM> cargo test --lib
///  voice_call::tests::live_ -- --ignored --nocapture`
#[tokio::test]
#[ignore = "calls the real Live API with the paid key; run by hand"]
async fn live_round_trip_with_a_recorded_question() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("kage::voice_call=debug")
        .with_test_writer()
        .try_init();
    let pcm = std::fs::read(std::env::var("KAGE_VOICE_LIVE_PCM").expect("KAGE_VOICE_LIVE_PCM")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut gateway = Gateway::new(settings(), roles(), dir.path().to_path_buf()).unwrap();
    let desk = attach_desk(&mut gateway,true).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(listener, Arc::new(gateway)));

    let phone = dial(addr, Some(OWNER)).await.expect("連不上閘道");
    let (mut mouth, mut ear) = phone.split();
    let first_audio: Arc<StdMutex<Vec<tokio::time::Instant>>> = Arc::default();
    let audio_bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let words: Arc<StdMutex<Vec<String>>> = Arc::default();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    {
        let (first_audio, audio_bytes, words) = (first_audio.clone(), audio_bytes.clone(), words.clone());
        tokio::spawn(async move {
            let mut ready_tx = Some(ready_tx);
            while let Some(Ok(message)) = ear.next().await {
                match message {
                    Message::Binary(b) => {
                        first_audio.lock().unwrap().push(tokio::time::Instant::now());
                        audio_bytes.fetch_add(b.len(), std::sync::atomic::Ordering::SeqCst);
                    }
                    Message::Text(t) => {
                        let v: Value = serde_json::from_str(t.as_str()).unwrap();
                        if v["type"] == "ready" {
                            if let Some(tx) = ready_tx.take() {
                                let _ = tx.send(());
                            }
                        }
                        words.lock().unwrap().push(v.to_string());
                    }
                    _ => {}
                }
            }
        });
    }
    tokio::time::timeout(Duration::from_secs(15), ready_rx).await.expect("等不到 ready").unwrap();

    let mut latencies = Vec::new();
    for turn in 1..=1 {
        // Real-time pace: 100 ms per chunk, then 0.8 s of silence. The clock
        // starts when the speech ends, before the silence: the model's own
        // end-of-speech detection is part of what the caller waits for.
        for chunk in pcm.chunks(3200) {
            mouth.send(Message::Binary(chunk.to_vec().into())).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let spoke = tokio::time::Instant::now();
        for _ in 0..8 {
            mouth.send(Message::Binary(vec![0u8; 3200].into())).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // Wait for the answer, then for 2 s of quiet.
        let deadline = spoke + Duration::from_secs(15);
        let mut first = None;
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let heard = first_audio.lock().unwrap().iter().copied().filter(|t| *t >= spoke).collect::<Vec<_>>();
            if first.is_none() {
                first = heard.first().copied();
            }
            let quiet = heard.last().is_some_and(|t| t.elapsed() > Duration::from_secs(2));
            if quiet || tokio::time::Instant::now() > deadline {
                break;
            }
        }
        let latency = first.map(|t| t.duration_since(spoke));
        eprintln!("turn {turn}: first audio after the speech ended = {latency:?}");
        latencies.push(latency);
    }
    mouth.send(Message::Text(json!({"type": "hangup"}).to_string().into())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;

    let month = usage::read(dir.path(), &usage::month_now()).unwrap();
    eprintln!("audio bytes back: {}", audio_bytes.load(std::sync::atomic::Ordering::SeqCst));
    eprintln!("messages: {:#?}", words.lock().unwrap());
    eprintln!("metered: {month:?}");
    check_booking(dir.path()).await;
    tokio::time::timeout(Duration::from_secs(120), async {
        while desk.documents.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.unwrap();
    let docs = desk.documents.lock().unwrap();
    assert!(docs[0].contains("交辦 1 件") && !docs[0].contains("轉錄未完成"));
    eprintln!("transcript: {}", docs[0]);
    let first_turn = latencies[0].expect("第一輪沒有收到任何聲音");
    assert!(first_turn < Duration::from_millis(1500), "講完到第一聲 {first_turn:?}，超過 1.5 秒");
    assert!(month.usd > 0.0 && month.usd < 0.01, "這通估計 US${}", month.usd);
}

// ── cargo-mutants gaps ──────────────────────────────────────────────────

#[tokio::test]
async fn a_calls_seconds_are_added_when_it_ends() {
    let h = harness().await;
    let mut phone = ready_call(&h).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    phone.send(Message::Text(json!({"type": "hangup"}).to_string().into())).await.unwrap();
    assert_eq!(next_ended(&mut phone).await["reason"], "hangup");
    let month = usage::month_now();
    eventually("通話秒數記進本月", || usage::read(h.dir.path(), &month).is_ok_and(|u| u.seconds >= 1)).await;
    assert_eq!(usage::read(h.dir.path(), &month).unwrap().calls, 1);
}

#[test]
fn the_month_is_taipei_year_and_month() {
    let month = usage::month_now();
    let taipei = chrono::Utc::now() + chrono::Duration::hours(8);
    assert_eq!(month, taipei.format("%Y-%m").to_string());
    assert!(chrono::NaiveDate::parse_from_str(&format!("{month}-01"), "%Y-%m-%d").is_ok(), "{month}");
}

#[test]
fn usage_adds_up_across_writes() {
    let dir = tempfile::tempdir().unwrap();
    let once = usage::Delta { usd: 0.5, calls: 1, seconds: 30 };
    usage::add(dir.path(), "2026-12", once).unwrap();
    let total = usage::add(dir.path(), "2026-12", once).unwrap();
    assert_eq!((total.calls, total.seconds), (2, 60));
    assert!((total.usd - 1.0).abs() < 1e-9, "{}", total.usd);
    assert_eq!(usage::read(dir.path(), "2026-12").unwrap(), total, "寫回檔的要跟回傳的一樣");
}

#[test]
fn a_bad_rate_is_named_in_the_problem() {
    let fields = ["input_text", "input_audio", "output_text", "output_audio"];
    for (i, name) in fields.iter().enumerate() {
        for bad in [-1.0, f64::NAN] {
            let mut s = settings();
            s.allowed_logins.remove(MEMBER);
            let rate = [&mut s.prices.input_text, &mut s.prices.input_audio,
                        &mut s.prices.output_text, &mut s.prices.output_audio];
            *rate.into_iter().nth(i).unwrap() = bad;
            let problems = s.problems(&roles());
            assert_eq!(problems.len(), 1, "{name}={bad}: {problems:?}");
            assert_eq!(problems[0].0, "prices");
            assert!(problems[0].1.starts_with(name), "要講出哪一個費率：{problems:?}");
        }
    }
    let mut s = settings();
    s.allowed_logins.remove(MEMBER);
    assert!(s.problems(&roles()).is_empty(), "預設費率要過");
}

#[test]
fn the_budget_must_be_above_zero() {
    for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        let mut s = settings();
        s.allowed_logins.remove(MEMBER);
        s.monthly_budget_usd = bad;
        let fields: Vec<_> = s.problems(&roles()).into_iter().map(|p| p.0).collect();
        assert_eq!(fields, vec!["monthly_budget_usd"], "budget={bad}");
    }
}

#[test]
fn held_audio_keeps_only_the_latest_chunks() {
    let mut buffer = std::collections::VecDeque::new();
    for i in 0..3u8 {
        push_capped(&mut buffer, vec![i]);
    }
    assert_eq!(buffer.len(), 3, "沒滿之前一塊都不丟");
    for i in 3..(HOLD_CHUNKS + 5) {
        push_capped(&mut buffer, (i as u32).to_le_bytes().to_vec());
    }
    assert_eq!(buffer.len(), HOLD_CHUNKS);
    assert_eq!(buffer.front().unwrap(), &5u32.to_le_bytes().to_vec(), "滿了丟最舊的");
}

#[test]
fn only_an_explicit_hangup_ends_the_call() {
    assert!(!is_hangup(r#"{"type":"ping"}"#));
    assert!(!is_hangup("invalid"));
    assert!(is_hangup(r#"{"type":"hangup"}"#));
}

#[test]
fn the_budget_month_rolls_over_at_taipei_midnight() {
    use chrono::TimeZone;
    let midnight = chrono::Utc.with_ymd_and_hms(2026, 12, 31, 16, 0, 0).unwrap();
    assert_eq!(usage::month_at(midnight - chrono::Duration::seconds(1)), "2026-12");
    assert_eq!(usage::month_at(midnight), "2027-01");
}

#[test]
fn known_audio_uses_its_rate_even_when_text_costs_more() {
    let prices = Prices { input_text: 5.0, input_audio: 2.0, ..Prices::default() };
    let rows = json!({
        "promptTokensDetails": [{"modality": "AUDIO", "tokenCount": 1_000_000}]
    });
    assert_eq!(usage::cost_usd(&rows, &prices), 2.0);
}

#[tokio::test]
async fn handoff_is_declared_and_unavailable_delivery_is_not_acknowledged() {
    let h = harness().await;
    let _phone = ready_call(&h).await;
    assert_eq!(h.live.received(0)[0]["setup"]["tools"][0]["functionDeclarations"][0]["name"], "hand_to_kage");
    h.live.send(0, json!({"toolCall":{"functionCalls":[{"name":"hand_to_kage","id":"a","args":{"request":"安排提醒"}}]}}));
    eventually("收到交辦失敗回覆", || h.live.received(0).len() >= 2).await;
    let reply = &h.live.received(0)[1]["toolResponse"]["functionResponses"][0];
    assert_eq!(reply["id"], "a");
    assert!(reply["response"]["error"].is_string());
}
// Keep Telegram, agent responses and the schedule local even in the paid test.
struct ReminderAgent;
#[async_trait::async_trait]
impl crate::bot::AgentDispatcher for ReminderAgent {
    async fn dispatch(
        &self,
        agent: &crate::agents::LoadedAgent,
        source_role: &str,
        text: &str,
    ) -> Result<crate::bot::AgentResponse, crate::bot::DispatchError> {
        assert_eq!(source_role, "operator");
        assert_eq!(agent.handle.name, "desk");
        let task = text.split_once("【通話中交辦（語音總機轉述）】").unwrap().1
            .replace(' ', "").replace("后天","後天").replace("点","點")
            .replace("电话费","電話費").replace("十點","10點");
        assert!(task.contains("後天") && task.contains("提醒") && task.contains("電話費"));
        assert!(task.contains("10點") || task.contains("10:00"));
        let day = chrono::Utc::now().with_timezone(&crate::cron::taipei_offset())
            + chrono::Duration::days(2);
        Ok(crate::bot::AgentResponse {
            text: format!(
                "已排提醒\n[KAGE_SCHEDULE: at={}T10:00, say=繳電話費]",
                day.format("%F")
            ),
            actual_model: None,
        })
    }
}

#[derive(Default)]
struct LocalDesk {
    _data:StdMutex<Option<tempfile::TempDir>>,
    messages: StdMutex<Vec<Value>>,
    documents: StdMutex<Vec<String>>,
    next: std::sync::atomic::AtomicI32,
}

#[cfg(test)]
async fn attach_desk(g: &mut Gateway, real_stt: bool) -> Arc<LocalDesk> {
    use crate::bot::teloxide_runner::handler_container_tests::smoke_services;
    let server = Arc::new(LocalDesk::default());
    let sink = server.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let sink = sink.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |req: Request<Body>| {
                    let sink = sink.clone();
                    async move {
                        let method = req.uri().path().to_lowercase();
                        let bytes = hyper::body::to_bytes(req.into_body()).await.unwrap();
                        if method.ends_with("senddocument") {
                            sink.documents
                                .lock()
                                .unwrap()
                                .push(String::from_utf8_lossy(&bytes).into_owned());
                        } else if method.ends_with("sendmessage") {
                            sink.messages
                                .lock()
                                .unwrap()
                                .push(serde_json::from_slice(&bytes).unwrap());
                        }
                        let mid = sink.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 100;
                        let result = if method.ends_with("sendmessagereaction")
                            || method.ends_with("sendchataction")
                        {
                            json!(true)
                        } else {
                            json!({"message_id":mid,"date":chrono::Utc::now().timestamp(),"message_thread_id":7,
                            "chat":{"id":-42,"type":"supergroup","title":"room","is_forum":true},"text":"sent"})
                        };
                        Ok::<_, Infallible>(Response::new(Body::from(
                            json!({"ok":true,"result":result}).to_string(),
                        )))
                    }
                });
                let _ = hyper::server::conn::Http::new()
                    .serve_connection(socket, service)
                    .await;
            });
        }
    });
    let bot = crate::bot::outbound::Tg::new(
        teloxide::Bot::new("123:test").set_api_url(url.parse().unwrap()),
    );
    let (mut services, _tmp) = smoke_services(&bot);
    *server._data.lock().unwrap()=Some(_tmp);
    let s = Arc::get_mut(&mut services).unwrap();
    s.data_dir = g.data_dir.clone();
    s.routing_config.supervisor_agent = Some("desk".into());
    s.routing_config.fallback_agent = "desk".into();
    s.routing_config.debounce_seconds = 0;
    s.dispatcher = Arc::new(ReminderAgent);
    s.roles.insert(
        "operator".into(),
        RoleSpec {
            chat_id: -42,
            user_id: Some(50),
            full_access: true,
            ..Default::default()
        },
    );
    s.agents.push(crate::agents::LoadedAgent {
        handle: crate::agents::AgentHandle {
            name: "desk".into(),
            repo_path: g.data_dir.clone(),
        },
        boundary: crate::config::BoundarySpec {
            allowed_roles: vec!["operator".into()],
            cannot_share_with: vec![],
            allowed_skills: None,
        },
        persistent_session: false,
        routing: Default::default(),
        thread_id: 7,
    });
    s.cron_store = Some(Arc::new(tokio::sync::Mutex::new(
        crate::cron::CronStore::load(&g.data_dir).unwrap(),
    )));
    if real_stt {
        s.voice.venv = Some(
            std::env::var_os("KAGE_TEST_VENV")
                .expect("KAGE_TEST_VENV")
                .into(),
        );
    } else {
        s.voice.stt = crate::config::schema::SttMode::Off;
    }
    g.roles = s.roles.clone();
    g.settings
        .allowed_logins
        .insert(OWNER.into(), "operator".into());
    g.bridge = Some(Bridge::new(bot, services).unwrap());
    server
}

async fn check_booking(data: &Path) {
    tokio::time::timeout(Duration::from_secs(20),async {
        while !crate::cron::CronStore::load(data).is_ok_and(|s| s.jobs.len()==1) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await.expect("排入隔離排程");
    let mut store = crate::cron::CronStore::load(data).unwrap();
    let job = &store.jobs[0];
    assert_eq!(job.message.as_deref(), Some("繳電話費"));
    assert_eq!(job.requested_by.as_ref().unwrap().role, "operator");
    let crate::cron::Schedule::OnceAt(at) = &job.schedule else { panic!("not a one-off") };
    let tz = crate::cron::taipei_offset();
    let when = crate::cron::parse_once_at(at).unwrap().with_timezone(&tz);
    let day = chrono::Utc::now().with_timezone(&tz) + chrono::Duration::days(2);
    assert_eq!(when.date_naive(),day.date_naive());
    assert_eq!(when.format("%T").to_string(),"10:00:00");
    let id = job.id.unwrap();
    eprintln!("isolated reminder {id}: {:?}", job.schedule);
    store.cancel_self_scheduled("desk", id).unwrap().unwrap();
    assert_eq!(
        crate::cron::CronStore::load(data)
            .unwrap()
            .pending_self_scheduled("desk"),
        0
    );
    eprintln!("isolated reminder {id} cancelled");
}

#[tokio::test]
async fn handoff_uses_the_callers_lane_and_logs_once_after_hangup() {
    let dir = tempfile::tempdir().unwrap();
    let mut gateway = Gateway::new(settings(), roles(), dir.path().into()).unwrap();
    let live = FakeLive::start().await;
    gateway.upstream_url = format!("ws://{}", live.addr);
    gateway.key = KeySource::Fixed("test".into());
    gateway.settings.port = 0;
    let desk = attach_desk(&mut gateway, false).await;
    let addr = listen(gateway).await.unwrap();
    let h = Harness { addr, live, dir };
    let mut phone = ready_call(&h).await;
    phone
        .send(Message::Binary(vec![1u8, 2].into()))
        .await
        .unwrap();
    let fc = json!({"id":"first","name":"hand_to_kage","args":{"role":"member","request":"後天早上十點提醒我繳電話費"}});
    h.live
        .send(0, json!({"toolCall":{"functionCalls":[fc,fc]}}));
    eventually("交辦收據", || {
        h.live
            .received(0)
            .iter()
            .any(|v| v["toolResponse"]["functionResponses"][1]["response"]["result"].is_string())
    })
    .await;
    h.live.send(
        0,
        json!({"serverContent":{"outputTranscription":{"text":"已交辦"}}}),
    );
    assert_eq!(next_json(&mut phone).await["text"], "已交辦");
    phone.close(None).await.unwrap();
    check_booking(h.dir.path()).await;
    eventually("逐字稿附檔", || {
        desk.documents.lock().unwrap().len() == 1
    })
    .await;
    let msgs = desk.messages.lock().unwrap();
    assert_eq!(msgs[0]["message_thread_id"], 7);
    assert_eq!(
        msgs.iter()
            .filter(|v| v["text"].as_str().unwrap().starts_with("【通話中交辦"))
            .count(),
        1
    );
    assert!(msgs
        .iter()
        .any(|v| v["text"].as_str().unwrap().contains("交辦 1 件")));
    let log = std::fs::read_to_string(h.dir.path().join("memory/conversation-log.jsonl")).unwrap();
    assert_eq!(
        log.lines()
            .filter(|l| serde_json::from_str::<Value>(l).unwrap()["channel"] == "call")
            .count(),
        1
    );
    let docs = desk.documents.lock().unwrap();
    assert!(docs[0].contains("已交辦") && docs[0].contains("轉錄未完成"));
}

#[tokio::test]
async fn invalid_tool_calls_never_post_as_the_caller() {
    let dir = tempfile::tempdir().unwrap();
    let mut g = Gateway::new(settings(),roles(),dir.path().into()).unwrap();
    let desk = attach_desk(&mut g,false).await;
    let mut call = Record::new("operator");
    let result = call.respond(g.bridge.as_ref(), &[
        json!({"name":"hand_to_kage","args":{"request":"test"}}),
        json!({"id":"2","name":"unknown","args":{"request":"test"}}),
        json!({"id":"3","name":"hand_to_kage","args":{"request":" "}}),
        json!({"id":"4","name":"hand_to_kage","args":{"request":"x".repeat(4001)}})
    ]).await;
    assert_eq!(result["toolResponse"]["functionResponses"].as_array().unwrap().len(),4);
    assert!(desk.messages.lock().unwrap().is_empty());
}

#[test]
fn boot_wires_calls_after_services_are_ready() {
    let src = include_str!("../main.rs").split(&["#[cfg(","test)]"].concat()).next().unwrap()
        .lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
    let at = src.find(&["voice_call::","start("].concat()).unwrap();
    assert!(src[..at].contains(&["svc.cron_store"," = Some("].concat()));
    assert!(src[at..].contains(&["run_teloxide","(bot, services,"].concat()));
}

#[tokio::test]
async fn loopback_gateway_accepts_http1_but_not_prior_knowledge_http2() {
    let h = harness().await;
    let url = format!("http://{}/status", h.addr);
    let request = |client: reqwest11::Client| client.get(&url).header(LOGIN_HEADER, OWNER);
    let builder = || crate::http::telegram_client_builder().no_proxy().timeout(Duration::from_secs(3));
    let http1 = builder().http1_only().build().unwrap();
    assert_eq!(request(http1).send().await.unwrap().status().as_u16(), 200);
    let http2 = builder().http2_prior_knowledge().build().unwrap();
    let err = request(http2).send().await.expect_err("local proxy hop must reject HTTP/2");
    assert!(!err.is_timeout() && !err.is_connect(), "unexpected failure: {err}");
}
