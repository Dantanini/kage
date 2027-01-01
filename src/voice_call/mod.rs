//! Phone calls with kage: a local page that talks to a live speech model.
//!
//! The phone opens `https://<this machine>.<tailnet>.ts.net/`; Tailscale
//! Serve forwards it to this gateway on `127.0.0.1:<port>`. The page streams
//! microphone audio over a websocket; the gateway relays it, server to
//! server, to the live model and plays the answer back. The API key never
//! reaches the browser, and everything that has to hold — who may call,
//! the monthly budget, the length of a call — is checked here:
//!
//! - **Loopback only.** The listener binds 127.0.0.1 (not configurable) and
//!   drops any peer that is not loopback.
//! - **Who.** Tailscale Serve adds `Tailscale-User-Login`; only logins
//!   listed in `voice_call.allowed_logins` whose role has `full_access` get
//!   anything but 403.
//! - **Money.** Every usage report from the model is priced and added to
//!   this month's file; at or above `monthly_budget_usd` new calls get 429.
//! - **Time.** A call ends at `max_minutes` (at most 15, the Live API's
//!   audio session limit without context compression).
//! - **GoAway.** The Live API closes a connection after about ten minutes,
//!   warning first; the gateway opens a fresh one that resumes the same
//!   session (session resumption handle) and switches over.
//!
//! Which vendor and model carry the call comes from
//! [`Vendor::realtime_voice`] — real-time voice is its own channel, not a
//! turn vendor, so turn routing is untouched.

mod handoff;
use handoff::{Bridge, Record};
pub mod usage;

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context as _};
use base64::Engine as _;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use hyper::{header, Body, Method, Request, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest, protocol::Role, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tracing::{debug, info, warn};

use crate::bot::vendor::{RealtimeVoice, Vendor};
use crate::config::RoleSpec;

/// The Live API's audio-only session limit without context compression.
pub const MAX_MINUTES_CAP: u32 = 15;

/// Google's Live API endpoint (v1beta `BidiGenerateContent`).
pub const LIVE_URL: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

/// Header Tailscale Serve sets to the tailnet user's login name.
const LOGIN_HEADER: &str = "tailscale-user-login";

/// Connecting to the model, and waiting for its setup to complete.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// One send to either side. A stalled network fills the socket buffer and a
/// send waits forever; past this the call ends, so hang-up and the time limit
/// are never stuck behind a write.
const SEND_TIMEOUT: Duration = Duration::from_secs(5);

const SWITCHBOARD: &str = "你是 kage 的電話總機。用台灣口語的繁體中文回答，一次一兩句。\
對方明確要求查資料、排提醒或做事時，呼叫 hand_to_kage，request 一律用台灣繁體中文，保留原意和時間，不自行補充。\
只有工具成功才說「好，交給 kage，結果會回 Telegram」，不可說已完成。失敗請對方到 Telegram 確認。";

/// `voice_call:` in config.yaml. Absent = off.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Nothing listens while false.
    pub enabled: bool,
    /// Local port. The gateway always binds 127.0.0.1; point Tailscale Serve
    /// at it (`tailscale serve --bg --https=443 http://127.0.0.1:<port>`).
    pub port: u16,
    /// Live model; unset = the vendor contract's default.
    pub model: Option<String>,
    /// Tailscale login (the `Tailscale-User-Login` header) → kage role.
    pub allowed_logins: BTreeMap<String, String>,
    /// New calls are refused once this month's metered cost reaches it.
    pub monthly_budget_usd: f64,
    /// Hard cap on one call, 1–15.
    pub max_minutes: u32,
    /// YAML file with the paid API key at `security.api_key`; unset =
    /// `$HOME/.config/gemini-api/config.yaml`. Never an environment variable.
    pub api_key_file: Option<PathBuf>,
    /// US dollars per million tokens.
    pub prices: Prices,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 8790,
            model: None,
            allowed_logins: BTreeMap::new(),
            monthly_budget_usd: 9.0,
            max_minutes: MAX_MINUTES_CAP,
            api_key_file: None,
            prices: Prices::default(),
        }
    }
}

/// US dollars per million tokens, by direction and modality.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Prices {
    /// Text sent to the model (instructions, context).
    pub input_text: f64,
    /// The caller's voice.
    pub input_audio: f64,
    /// Text the model produces.
    pub output_text: f64,
    /// The model's voice.
    pub output_audio: f64,
}

impl Default for Prices {
    /// The live model's published rates. Output text has no separate figure
    /// on the price page, so it is charged at the audio rate — estimate high.
    fn default() -> Self {
        Self { input_text: 0.75, input_audio: 3.0, output_text: 12.0, output_audio: 12.0 }
    }
}

impl Prices {
    /// Every rate with its name; no `..`, so a new field cannot slip past
    /// validation.
    fn named(&self) -> [(&'static str, f64); 4] {
        let Prices { input_text, input_audio, output_text, output_audio } = *self;
        [
            ("input_text", input_text),
            ("input_audio", input_audio),
            ("output_text", output_text),
            ("output_audio", output_audio),
        ]
    }
}

impl Settings {
    /// Config errors as `(field, message)`; empty = fine.
    pub fn problems(&self, roles: &HashMap<String, RoleSpec>) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if self.port == 0 {
            out.push(("port", "不能是 0".to_string()));
        }
        if self.max_minutes == 0 || self.max_minutes > MAX_MINUTES_CAP {
            out.push(("max_minutes", format!("要在 1–{MAX_MINUTES_CAP} 分之間")));
        }
        if !(self.monthly_budget_usd.is_finite() && self.monthly_budget_usd > 0.0) {
            out.push(("monthly_budget_usd", "要是大於 0 的數字".to_string()));
        }
        for (name, rate) in self.prices.named() {
            if !(rate.is_finite() && rate >= 0.0) {
                out.push(("prices", format!("{name} 要是 0 以上的數字")));
            }
        }
        if matches!(&self.model, Some(m) if m.trim().is_empty()) {
            out.push(("model", "不能是空字串；不設就用預設模型".to_string()));
        }
        if self.enabled && self.allowed_logins.is_empty() {
            out.push(("allowed_logins", "開了通話卻沒有任何登入可以打".to_string()));
        }
        for (login, role) in &self.allowed_logins {
            match roles.get(role) {
                None => out.push(("allowed_logins", format!("{login} 對到的角色 {role} 不存在"))),
                Some(spec) if !spec.full_access => out.push((
                    "allowed_logins",
                    format!("{login} 對到的角色 {role} 沒有 full_access；通話目前只開給主人"),
                )),
                Some(_) => {}
            }
        }
        out
    }
}

/// The live model for a call: `voice_call.model`, else the default of the
/// first vendor whose contract can carry one.
pub fn live_model(settings: &Settings) -> Result<String, String> {
    for vendor in Vendor::ALL {
        match vendor.realtime_voice() {
            RealtimeVoice::GeminiLive { default_model } => {
                return Ok(settings.model.clone().unwrap_or_else(|| default_model.to_string()));
            }
            RealtimeVoice::NotApplicable(_) => continue,
        }
    }
    Err("沒有任何廠商能接即時語音（vendor.rs 的 realtime_voice）".to_string())
}

/// Bind the gateway on 127.0.0.1 and serve it in the background.
pub async fn start(
    settings: &Settings,
    bot: crate::bot::outbound::Tg,
    services: Arc<crate::bot::BotServices>,
) -> anyhow::Result<SocketAddr> {
    let mut gateway = Gateway::new(settings.clone(), services.roles.clone(), services.data_dir.clone())
        .map_err(anyhow::Error::msg)?;
    gateway.bridge = Some(Bridge::new(bot, services)?);
    listen(gateway).await
}

async fn listen(gateway: Gateway) -> anyhow::Result<SocketAddr> {
    let settings = &gateway.settings;
    // Loopback, never configurable: the outside world reaches this only
    // through Tailscale Serve on the same machine.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, settings.port))
        .await
        .with_context(|| format!("通話閘道綁不到 127.0.0.1:{}", settings.port))?;
    let addr = listener.local_addr()?;
    tokio::spawn(serve(listener, Arc::new(gateway)));
    Ok(addr)
}

/// Only connections from this machine are served.
pub(crate) fn peer_allowed(peer: SocketAddr) -> bool {
    peer.ip().is_loopback()
}

enum KeySource {
    File(PathBuf),
    #[cfg(test)]
    Fixed(String),
}

/// Who is calling, from the Tailscale login.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Caller {
    pub(crate) login: String,
    pub(crate) role: String,
}

enum Budget {
    Open(f64),
    Spent(f64),
    Unreadable(String),
}

pub(crate) struct Gateway {
    bridge: Option<Bridge>,
    settings: Settings,
    roles: HashMap<String, RoleSpec>,
    data_dir: PathBuf,
    model: String,
    upstream_url: String,
    key: KeySource,
    max_call: Duration,
    send_timeout: Duration,
    /// Spend not yet in the month's file because the write failed. Counted
    /// in every budget check and retried with the next report; the lock
    /// also serialises every read-modify-write of the file.
    unrecorded: tokio::sync::Mutex<usage::Delta>,
}

impl Gateway {
    pub(crate) fn new(
        settings: Settings,
        roles: HashMap<String, RoleSpec>,
        data_dir: PathBuf,
    ) -> Result<Self, String> {
        let model = live_model(&settings)?;
        let key_file = settings.api_key_file.clone().unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(".config/gemini-api/config.yaml")
        });
        let minutes = settings.max_minutes.clamp(1, MAX_MINUTES_CAP);
        Ok(Self {
            bridge: None,
            max_call: Duration::from_secs(u64::from(minutes) * 60),
            settings,
            roles,
            data_dir,
            model,
            upstream_url: LIVE_URL.to_string(),
            key: KeySource::File(key_file),
            send_timeout: SEND_TIMEOUT,
            unrecorded: tokio::sync::Mutex::new(usage::Delta::default()),
        })
    }

    /// The listed login, mapped to a role that has full access — or the 403
    /// to send instead.
    fn identify(&self, headers: &header::HeaderMap) -> Result<Caller, Response<Body>> {
        let login = headers
            .get(LOGIN_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let Some(login) = login else {
            return Err(plain(StatusCode::FORBIDDEN, "沒有 Tailscale 登入資訊：請從 tailnet 的網址打開"));
        };
        let role = self
            .settings
            .allowed_logins
            .iter()
            .find(|(listed, _)| listed.eq_ignore_ascii_case(login))
            .map(|(_, role)| role.clone());
        let Some(role) = role else {
            return Err(plain(StatusCode::FORBIDDEN, "這個登入沒有開通話"));
        };
        match self.roles.get(&role) {
            Some(spec) if spec.full_access => Ok(Caller { login: login.to_string(), role }),
            _ => Err(plain(StatusCode::FORBIDDEN, "通話目前只開給主人")),
        }
    }

    /// This month's spend against the budget. Spend that earlier failed to
    /// be written is written first; while it still cannot be, no call starts.
    async fn budget(&self) -> Budget {
        let month = usage::month_now();
        let spent = {
            let mut unrecorded = self.unrecorded.lock().await;
            if *unrecorded != usage::Delta::default() {
                match usage::add(&self.data_dir, &month, *unrecorded) {
                    Ok(_) => *unrecorded = usage::Delta::default(),
                    Err(e) => return Budget::Unreadable(format!("先前的用量還寫不進檔：{e:#}")),
                }
            }
            usage::read(&self.data_dir, &month)
        };
        match spent {
            Ok(month) if month.usd < self.settings.monthly_budget_usd => Budget::Open(month.usd),
            Ok(month) => Budget::Spent(month.usd),
            Err(e) => Budget::Unreadable(format!("{e:#}")),
        }
    }

    async fn status(&self) -> Response<Body> {
        let cap = self.settings.monthly_budget_usd;
        let body = match self.budget().await {
            Budget::Open(usd) => json!({
                "ok": true,
                "month_used_usd": (usd * 100.0).round() / 100.0,
                "monthly_budget_usd": cap,
                "max_minutes": self.settings.max_minutes,
            }),
            Budget::Spent(usd) => json!({
                "ok": false,
                "reason": "budget",
                "message": format!("本月通話額度用完（已用 US${usd:.2}／{cap:.2}）"),
            }),
            Budget::Unreadable(e) => json!({
                "ok": false,
                "reason": "usage_unreadable",
                "message": format!("讀不到本月用量，先不接：{e}"),
            }),
        };
        Response::builder()
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from(body.to_string()))
            .expect("static response")
    }

    /// Accept the browser's websocket and run the call on it.
    async fn upgrade(self: Arc<Self>, req: &mut Request<Body>, caller: Caller) -> Response<Body> {
        // The Tailscale login rides on every request from the phone, whatever
        // page made it — a browser lets any site open a websocket here. Only
        // this page's own origin may start a call.
        if !same_origin(req.headers()) {
            return plain(StatusCode::FORBIDDEN, "只接受這個頁面自己發起的通話");
        }
        match self.budget().await {
            Budget::Open(_) => {}
            Budget::Spent(usd) => {
                let cap = self.settings.monthly_budget_usd;
                return plain(
                    StatusCode::TOO_MANY_REQUESTS,
                    &format!("本月通話額度用完（已用 US${usd:.2}／{cap:.2}）"),
                );
            }
            Budget::Unreadable(e) => {
                return plain(StatusCode::SERVICE_UNAVAILABLE, &format!("讀不到本月用量，先不接：{e}"));
            }
        }
        let wants_websocket = req
            .headers()
            .get(header::UPGRADE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
        let key = req.headers().get(header::SEC_WEBSOCKET_KEY).cloned();
        let Some(key) = key.filter(|_| wants_websocket) else {
            return plain(StatusCode::BAD_REQUEST, "這裡只接 websocket");
        };
        let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
        let on_upgrade = hyper::upgrade::on(req);
        tokio::spawn(async move {
            match on_upgrade.await {
                Ok(upgraded) => {
                    let browser = WebSocketStream::from_raw_socket(upgraded, Role::Server, None).await;
                    self.run_call(browser, caller).await;
                }
                Err(e) => warn!("voice_call: websocket upgrade failed: {e}"),
            }
        });
        Response::builder()
            .status(StatusCode::SWITCHING_PROTOCOLS)
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "websocket")
            .header(header::SEC_WEBSOCKET_ACCEPT, accept)
            .body(Body::empty())
            .expect("static response")
    }

    /// Add to the month's file; `false` when it could not be written (the
    /// amount is kept and retried, and no new call starts until it is).
    async fn meter(&self, month: &str, delta: usage::Delta) -> bool {
        let mut unrecorded = self.unrecorded.lock().await;
        let total = unrecorded.plus(delta);
        match usage::add(&self.data_dir, month, total) {
            Ok(_) => {
                *unrecorded = usage::Delta::default();
                true
            }
            Err(e) => {
                *unrecorded = total;
                warn!("voice_call: usage not written (kept in memory): {e:#}");
                false
            }
        }
    }

    fn api_key(&self) -> anyhow::Result<String> {
        match &self.key {
            KeySource::File(path) => read_api_key(path),
            #[cfg(test)]
            KeySource::Fixed(key) => Ok(key.clone()),
        }
    }

    /// One call, start to hang-up. Counted as soon as it starts; its
    /// seconds are added when it ends.
    async fn run_call<S>(self: Arc<Self>, browser: WebSocketStream<S>, caller: Caller)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let mut record = Record::new(&caller.role);
        let month = usage::month_now();
        let started = tokio::time::Instant::now();
        let (mut to_browser, mut from_browser) = browser.split();
        // A call whose start cannot be written never opens a paid line.
        let outcome = if self.meter(&month, usage::Delta { calls: 1, ..Default::default() }).await {
            info!("voice_call: call started (role {})", caller.role);
            self.relay(&mut to_browser, &mut from_browser, &month, &mut record).await
        } else {
            Err(anyhow!("用量寫不進檔，先不接"))
        };
        let seconds = started.elapsed().as_secs();
        self.meter(&month, usage::Delta { seconds, ..Default::default() }).await;
        self.hang_up(&mut to_browser, &outcome).await;
        if let Some(bridge) = &self.bridge {
            if let Err(err) = bridge.finish(record, seconds, &month, self.settings.monthly_budget_usd).await {
                warn!("voice_call: saving call failed: {err:#}");
            }
        }
        match outcome {
            Ok(reason) => info!("voice_call: call ended after {seconds}s ({reason})"),
            Err(e) => warn!("voice_call: call ended after {seconds}s: {e:#}"),
        }
    }

    /// Tell the phone why the call ended and close it — bounded like every
    /// other send, so a stalled phone cannot keep the call task alive.
    async fn hang_up<Tx>(&self, to_browser: &mut Tx, outcome: &anyhow::Result<&'static str>)
    where
        Tx: Sink<Message, Error = tungstenite::Error> + Unpin,
    {
        let ended = match outcome {
            Ok(reason) => json!({"type": "ended", "reason": reason}),
            Err(e) => json!({"type": "ended", "reason": "error", "message": format!("{e:#}")}),
        };
        let _ = send_within(self.send_timeout, to_browser, text(&ended), "電話那頭").await;
        let _ = tokio::time::timeout(self.send_timeout, to_browser.close()).await;
    }

    /// Shuttle audio between the browser and the live model until hang-up,
    /// the time limit, or a failure. Returns why the call ended.
    ///
    /// When a line closes — the server's planned close after GoAway, or a
    /// drop — the session resumes on a new line from the latest resumption
    /// handle, and everything the caller said after that handle (on the old
    /// line, and while no line was up) is replayed on it. Hang-up and the
    /// time limit keep working throughout.
    async fn relay<Tx, Rx>(
        &self,
        to_browser: &mut Tx,
        from_browser: &mut Rx,
        month: &str,
        record: &mut Record,
    ) -> anyhow::Result<&'static str>
    where
        Tx: Sink<Message, Error = tungstenite::Error> + Unpin,
        Rx: Stream<Item = Result<Message, tungstenite::Error>> + Unpin,
    {
        let key = self.api_key()?;
        let first =
            connect_upstream(self.upstream_url.clone(), key.clone(), setup_message(&self.model, None))
                .await?;
        let mut lines = Lines { current: Some(first), ..Lines::default() };
        let ready = text(&json!({"type": "ready", "max_minutes": self.settings.max_minutes}));
        send_within(self.send_timeout, to_browser, ready, "電話那頭").await?;
        let deadline = tokio::time::sleep(self.max_call);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => return Ok("time_limit"),
                incoming = from_browser.next() => match incoming {
                    Some(Ok(Message::Binary(pcm))) => {
                        record.hear(&pcm)?;
                        match lines.current.as_mut() {
                        Some(line) => match tokio::time::timeout(self.send_timeout, line.send_audio(&pcm)).await {
                            Ok(Ok(())) => lines.heard(pcm.to_vec()),
                            // The line is going down; its close is handled below.
                            Ok(Err(e)) => {
                                warn!("voice_call: audio not sent upstream: {e}");
                                lines.hold(pcm.to_vec());
                            }
                            Err(_) => bail!("送不出聲音給模型（卡住超過 {:?}）", self.send_timeout),
                        },
                        None => lines.hold(pcm.to_vec()),
                        }
                    },
                    Some(Ok(Message::Text(t))) if is_hangup(t.as_str()) => return Ok("hangup"),
                    Some(Ok(Message::Close(_))) | None => return Ok("hangup"),
                    Some(Err(_)) => return Ok("browser_gone"),
                    Some(Ok(_)) => {}
                },
                event = next_from(&mut lines.current) => match event {
                    Some(Ok(message)) => {
                        let Some(value) = message_json(&message) else { continue };
                        let events = live_events(&value);
                        // Money first: nothing below (a send to a phone that
                        // just went away) may skip counting it. Spend that
                        // cannot be written ends the call.
                        for event in &events {
                            if let LiveEvent::Usage(meta) = event {
                                debug!("voice_call: usage report {meta}");
                                let usd = usage::cost_usd(meta, &self.settings.prices);
                                if !self.meter(month, usage::Delta { usd, ..Default::default() }).await {
                                    bail!("用量寫不進檔，先掛斷");
                                }
                            }
                        }
                        if let Some(calls) = value.pointer("/toolCall/functionCalls").and_then(Value::as_array) {
                            let response = record.respond(self.bridge.as_ref(), calls).await;
                            if let Some(line) = &mut lines.current {
                                send_within(self.send_timeout, &mut line.tx, text(&response), "模型").await?;
                            }
                        }
                        for event in events {
                            match event {
                                LiveEvent::Usage(_) => {}
                                LiveEvent::Audio(pcm) => {
                                    let audio = Message::Binary(pcm.into());
                                    send_within(self.send_timeout, to_browser, audio, "電話那頭").await?
                                }
                                LiveEvent::Interrupted => {
                                    let stop = text(&json!({"type": "interrupted"}));
                                    send_within(self.send_timeout, to_browser, stop, "電話那頭").await?
                                }
                                LiveEvent::Transcript { who, text: words } => {
                                    if who == "kage" { record.answer.push_str(&words); }
                                    let line = text(&json!({"type": "transcript", "who": who, "text": words}));
                                    send_within(self.send_timeout, to_browser, line, "電話那頭").await?
                                }
                                LiveEvent::Handle(h) => {
                                    lines.handle = Some(h);
                                    lines.since_handle.clear();
                                }
                                LiveEvent::GoAway => {
                                    info!("voice_call: GoAway — resuming when this line closes")
                                }
                            }
                        }
                    }
                    _ => {
                        // This line closed: resume on a new one in the
                        // background, so hang-up and the time limit still work.
                        lines.current = None;
                        if lines.opening.is_none() {
                            // Without a handle a new line would be a blank
                            // session that forgot the conversation.
                            let Some(h) = lines.handle.clone() else { return Ok("upstream_closed") };
                            info!("voice_call: line closed — resuming");
                            lines.opening = Some(tokio::spawn(connect_upstream(
                                self.upstream_url.clone(),
                                key.clone(),
                                setup_message(&self.model, Some(&h)),
                            )));
                        }
                        if !lines.down_notified {
                            let notice = text(&json!({"type": "reconnecting"}));
                            send_within(self.send_timeout, to_browser, notice, "電話那頭").await?;
                            lines.down_notified = true;
                        }
                    }
                },
                opened = wait_for(&mut lines.opening) => {
                    lines.opening = None;
                    match opened {
                        Ok(Ok(line)) => self.take_line(line, &mut lines, to_browser).await?,
                        Ok(Err(e)) => return Err(e.context("續接失敗")),
                        Err(e) => bail!("續接中斷：{e}"),
                    }
                }
            }
        }
    }

    /// Carry on over a resumed line: replay what the session has not heard
    /// since its handle, then tell the page the call is back. If the replay
    /// fails the buffers stay as they are — the broken line's close resumes
    /// again and replays them there.
    async fn take_line<Tx>(&self, line: Upstream, lines: &mut Lines, to_browser: &mut Tx) -> anyhow::Result<()>
    where
        Tx: Sink<Message, Error = tungstenite::Error> + Unpin,
    {
        let current = lines.current.insert(line);
        for chunk in lines.since_handle.iter().chain(lines.held.iter()) {
            match tokio::time::timeout(self.send_timeout, current.send_audio(chunk)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    warn!("voice_call: replay on the resumed line failed: {e}");
                    return Ok(());
                }
                Err(_) => bail!("送不出聲音給模型（卡住超過 {:?}）", self.send_timeout),
            }
        }
        // What was held is now part of what this line heard since its handle.
        let held = std::mem::take(&mut lines.held);
        for chunk in held {
            lines.heard(chunk);
        }
        if std::mem::take(&mut lines.down_notified) {
            let back = text(&json!({"type": "resumed"}));
            send_within(self.send_timeout, to_browser, back, "電話那頭").await?;
        }
        info!("voice_call: call resumed on a new line");
        Ok(())
    }

}

/// How much of the caller's audio is kept for a replay: 100 chunks of
/// 100 ms, per buffer.
const HOLD_CHUNKS: usize = 100;

/// The lines of one call to the live model.
#[derive(Default)]
struct Lines {
    /// Carrying the call; `None` while a closed line is being resumed.
    current: Option<Upstream>,
    /// Being opened to resume the session.
    opening: Option<tokio::task::JoinHandle<anyhow::Result<Upstream>>>,
    /// Latest session resumption handle.
    handle: Option<String>,
    /// The caller's audio the current line took after the latest handle —
    /// lost with that line unless replayed.
    since_handle: std::collections::VecDeque<Vec<u8>>,
    /// The caller's audio while no line was up.
    held: std::collections::VecDeque<Vec<u8>>,
    /// The page was told the call is reconnecting.
    down_notified: bool,
}

impl Lines {
    fn heard(&mut self, chunk: Vec<u8>) {
        push_capped(&mut self.since_handle, chunk);
    }

    fn hold(&mut self, chunk: Vec<u8>) {
        push_capped(&mut self.held, chunk);
    }
}

fn push_capped(buffer: &mut std::collections::VecDeque<Vec<u8>>, chunk: Vec<u8>) {
    if buffer.len() >= HOLD_CHUNKS {
        buffer.pop_front();
    }
    buffer.push_back(chunk);
}

async fn send_within<Tx>(limit: Duration, sink: &mut Tx, message: Message, side: &str) -> anyhow::Result<()>
where
    Tx: Sink<Message, Error = tungstenite::Error> + Unpin,
{
    match tokio::time::timeout(limit, sink.send(message)).await {
        Ok(sent) => Ok(sent?),
        Err(_) => bail!("{side}卡住超過 {limit:?}，掛斷"),
    }
}

async fn next_from(line: &mut Option<Upstream>) -> Option<Result<Message, tungstenite::Error>> {
    match line {
        Some(line) => line.rx.next().await,
        None => std::future::pending().await,
    }
}

async fn wait_for<T>(task: &mut Option<tokio::task::JoinHandle<T>>) -> Result<T, tokio::task::JoinError> {
    match task {
        Some(handle) => handle.await,
        None => std::future::pending().await,
    }
}

/// Serve connections until the listener fails. Non-loopback peers are
/// dropped before a byte is read.
pub(crate) async fn serve(listener: TcpListener, gateway: Arc<Gateway>) {
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                warn!("voice_call: accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        if !peer_allowed(peer) {
            warn!("voice_call: refused a connection from {peer}");
            continue;
        }
        let gateway = gateway.clone();
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |req| route(gateway.clone(), req));
            if let Err(e) = hyper::server::conn::Http::new()
                // Only the local HTTP/1.1 proxy hop and WebSocket upgrade are needed.
                .http1_only(true)
                .serve_connection(stream, service)
                .with_upgrades()
                .await
            {
                info!("voice_call: connection ended: {e}");
            }
        });
    }
}

async fn route(gateway: Arc<Gateway>, mut req: Request<Body>) -> Result<Response<Body>, Infallible> {
    let caller = match gateway.identify(req.headers()) {
        Ok(caller) => caller,
        Err(refusal) => return Ok(refusal),
    };
    let is_get = req.method() == Method::GET;
    let path = req.uri().path().to_string();
    Ok(match (is_get, path.as_str()) {
        (true, "/") => page(),
        (true, "/status") => gateway.status().await,
        (true, "/ws") => gateway.clone().upgrade(&mut req, caller).await,
        _ => plain(StatusCode::NOT_FOUND, "not found"),
    })
}

fn page() -> Response<Body> {
    Response::builder()
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(include_str!("page.html")))
        .expect("static response")
}

/// `Origin` names the host this request was sent to (`Host`, or the
/// `X-Forwarded-Host` a proxy in front of us passed on). Browsers always
/// send `Origin` on a websocket handshake; a missing one is refused.
pub(crate) fn same_origin(headers: &header::HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(origin_host) = origin.strip_prefix("https://").or_else(|| origin.strip_prefix("http://")) else {
        return false;
    };
    [header::HOST.as_str(), "x-forwarded-host"]
        .iter()
        .filter_map(|name| headers.get(*name).and_then(|v| v.to_str().ok()))
        .any(|host| host.eq_ignore_ascii_case(origin_host))
}

fn plain(status: StatusCode, message: &str) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(message.to_string()))
        .expect("static response")
}

fn text(value: &Value) -> Message {
    Message::Text(value.to_string().into())
}

fn is_hangup(message: &str) -> bool {
    serde_json::from_str::<Value>(message)
        .ok()
        .and_then(|v| v.get("type").and_then(Value::as_str).map(|t| t == "hangup"))
        .unwrap_or(false)
}

/// The paid key, read from its YAML file (`security.api_key`).
pub(crate) fn read_api_key(path: &Path) -> anyhow::Result<String> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("讀不到金鑰檔 {}", path.display()))?;
    let doc: serde_yaml::Value = serde_yaml::from_str(&raw)
        .with_context(|| format!("金鑰檔 {} 不是 YAML", path.display()))?;
    doc.get("security")
        .and_then(|s| s.get("api_key"))
        .and_then(serde_yaml::Value::as_str)
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("金鑰檔 {} 沒有 security.api_key", path.display()))
}

/// The first message on every line: model, voice answers, transcripts both
/// ways, and session resumption (with the handle when resuming).
fn setup_message(model: &str, resume: Option<&str>) -> Value {
    let resumption = match resume {
        Some(handle) => json!({"handle": handle}),
        None => json!({}),
    };
    json!({"setup": {
        "model": format!("models/{model}"),
        "generationConfig": {"responseModalities": ["AUDIO"]},
        "systemInstruction": {"parts": [{"text": SWITCHBOARD}]},
        "tools": [{"functionDeclarations": [{
            "name": "hand_to_kage", "description": "將來電者明確交辦的事交給 kage，結果回 Telegram",
            "parameters": {"type":"OBJECT","properties":{"request":{"type":"STRING"}},"required":["request"]}
        }]}],
        "inputAudioTranscription": {},
        "outputAudioTranscription": {},
        "sessionResumption": resumption,
    }})
}

type LiveSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Upstream {
    tx: futures_util::stream::SplitSink<LiveSocket, Message>,
    rx: futures_util::stream::SplitStream<LiveSocket>,
}

impl Upstream {
    async fn send_audio(&mut self, pcm: &[u8]) -> Result<(), tungstenite::Error> {
        let chunk = json!({"realtimeInput": {"audio": {
            "data": base64::engine::general_purpose::STANDARD.encode(pcm),
            "mimeType": "audio/pcm;rate=16000",
        }}});
        self.tx.send(text(&chunk)).await
    }
}

/// Open a line to the live model and wait for its setup to complete.
async fn connect_upstream(url: String, key: String, setup: Value) -> anyhow::Result<Upstream> {
    let mut request = url.as_str().into_client_request()?;
    let key = tungstenite::http::HeaderValue::from_str(&key)
        .map_err(|_| anyhow!("API 金鑰含不合法字元"))?;
    request.headers_mut().insert("x-goog-api-key", key);
    let (socket, _) = tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio_tungstenite::connect_async_tls_with_config(
            request,
            None,
            true,
            Some(crate::http::websocket_tls()),
        ),
    )
    .await
    .map_err(|_| anyhow!("連即時語音模型逾時"))??;
    let (mut tx, mut rx) = socket.split();
    tx.send(text(&setup)).await?;
    let ready = tokio::time::timeout(CONNECT_TIMEOUT, async {
        while let Some(message) = rx.next().await {
            let message = message?;
            if let Message::Close(frame) = &message {
                let reason = frame.as_ref().map(|f| f.reason.to_string()).unwrap_or_default();
                bail!("即時語音模型拒絕連線：{reason}");
            }
            if message_json(&message).is_some_and(|v| v.get("setupComplete").is_some()) {
                return Ok(());
            }
        }
        bail!("即時語音模型在設定完成前斷線")
    })
    .await
    .map_err(|_| anyhow!("等即時語音模型設定完成逾時"))?;
    ready?;
    Ok(Upstream { tx, rx })
}

fn message_json(message: &Message) -> Option<Value> {
    match message {
        Message::Text(t) => serde_json::from_str(t.as_str()).ok(),
        Message::Binary(b) => serde_json::from_slice(b).ok(),
        _ => None,
    }
}

/// What one Live server message means for the call.
#[derive(Debug, Clone, PartialEq)]
enum LiveEvent {
    /// 24 kHz 16-bit PCM to play.
    Audio(Vec<u8>),
    /// The caller spoke over the answer: stop playing.
    Interrupted,

    Transcript { who: &'static str, text: String },
    /// A `usageMetadata` report to price.
    Usage(Value),
    /// A session resumption handle for the next line.
    Handle(String),
    /// The server will close this line soon.
    GoAway,
}

fn live_events(message: &Value) -> Vec<LiveEvent> {
    let mut events = Vec::new();
    if let Some(content) = message.get("serverContent") {
        if content.get("interrupted").and_then(Value::as_bool) == Some(true) {
            events.push(LiveEvent::Interrupted);
        }
        let parts = content
            .pointer("/modelTurn/parts")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        for part in parts {
            if let Some(data) = part.pointer("/inlineData/data").and_then(Value::as_str) {
                if let Ok(pcm) = base64::engine::general_purpose::STANDARD.decode(data) {
                    events.push(LiveEvent::Audio(pcm));
                }
            }
        }
        for (key, who) in [("inputTranscription", "caller"), ("outputTranscription", "kage")] {
            if let Some(words) = content.pointer(&format!("/{key}/text")).and_then(Value::as_str) {
                if !words.is_empty() {
                    events.push(LiveEvent::Transcript { who, text: words.to_string() });
                }
            }
        }
    }
    if let Some(meta) = message.get("usageMetadata") {
        events.push(LiveEvent::Usage(meta.clone()));
    }
    if let Some(update) = message.get("sessionResumptionUpdate") {
        let resumable = update.get("resumable").and_then(Value::as_bool).unwrap_or(false);
        if let Some(h) = update.get("newHandle").and_then(Value::as_str).filter(|h| !h.is_empty()) {
            if resumable {
                events.push(LiveEvent::Handle(h.to_string()));
            }
        }
    }
    if message.get("goAway").is_some() {
        events.push(LiveEvent::GoAway);
    }
    events
}

#[cfg(test)]
mod tests;
