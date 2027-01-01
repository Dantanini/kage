//! Provider-neutral model subscription login over Telegram.
//!
//! /modelauth is only transport/orchestration. Vendor details live behind
//! ModelAuthProvider, so adding Codex later does not change the Telegram
//! security path.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

const DEFAULT_AUTH_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProviderInfo {
    pub(crate) id: &'static str,
    pub(crate) label: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModelAuthCallback {
    PickProvider { provider: String },
    Cancel,
}

impl ModelAuthCallback {
    pub(crate) fn to_data(&self) -> String {
        match self {
            Self::PickProvider { provider } => format!("ma:p:{provider}"),
            Self::Cancel => "ma:c".to_string(),
        }
    }

    pub(crate) fn from_data(data: &str) -> Option<Self> {
        if data == "ma:c" {
            return Some(Self::Cancel);
        }
        let provider = data.strip_prefix("ma:p:")?;
        if !valid_provider_id(provider) {
            return None;
        }
        Some(Self::PickProvider {
            provider: provider.to_string(),
        })
    }
}

fn valid_provider_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn parse_model_auth_command(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    let command = trimmed.split('@').next().unwrap_or(trimmed);
    command.eq_ignore_ascii_case(crate::bot::commands::CommandId::Modelauth.keyword())
}

fn extract_authorization_url(text: &str) -> Option<String> {
    // URL output can be decorated with ANSI colour and OSC-8 hyperlinks.
    // Match the displayed authorize URL rather than copying terminal control
    // bytes into Telegram.
    let re = regex::Regex::new(r#"https://[^\s\x1b\x07"'<>]*authorize[^\s\x1b\x07"'<>]*"#)
        .expect("static authorize URL regex");
    re.find_iter(text)
        .map(|m| m.as_str().trim_end_matches(['.', ',', ')', ']']))
        .max_by_key(|url| url.len())
        .map(str::to_string)
}

fn validate_code(code: &str) -> Result<&str, ModelAuthError> {
    let trimmed = code.trim();
    if trimmed.is_empty()
        || trimmed.len() > 4096
        || trimmed.contains('\n')
        || trimmed.contains('\r')
    {
        return Err(ModelAuthError::InvalidCode);
    }
    Ok(trimmed)
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum ModelAuthError {
    #[error("unknown provider")]
    UnknownProvider,
    #[error("another login is already active")]
    Busy,
    #[error("invalid authorization code")]
    InvalidCode,
    #[error("provider login could not start")]
    StartFailed,
    #[error("provider did not return an authorization URL")]
    MissingAuthorizationUrl,
    #[error("provider rejected the authorization code")]
    LoginFailed,
    #[error("provider login could not be verified")]
    VerificationFailed,
}

#[async_trait]
pub(crate) trait ModelAuthSession: Send {
    async fn submit(self: Box<Self>, code: &str) -> Result<(), ModelAuthError>;
}

pub(crate) struct ProviderStart {
    pub(crate) authorization_url: String,
    pub(crate) session: Box<dyn ModelAuthSession>,
}

#[async_trait]
pub(crate) trait ModelAuthProvider: Send + Sync {
    fn info(&self) -> ProviderInfo;
    async fn begin(&self) -> Result<ProviderStart, ModelAuthError>;
}

#[derive(Debug)]
pub(crate) struct StartedAuth {
    pub(crate) provider: String,
    pub(crate) provider_label: String,
    pub(crate) authorization_url: String,
}

struct ActiveAuth {
    provider: String,
    provider_label: String,
    user_id: i64,
    chat_id: i64,
    prompt_message_id: Option<i32>,
    created_at: Instant,
    session: Box<dyn ModelAuthSession>,
}

struct RetiredPrompt {
    user_id: i64,
    chat_id: i64,
    prompt_message_id: i32,
    retired_at: Instant,
}

#[derive(Default)]
struct AuthState {
    active: Option<ActiveAuth>,
    retired: Vec<RetiredPrompt>,
}

impl AuthState {
    fn clean(&mut self, ttl: Duration) {
        self.retired
            .retain(|prompt| prompt.retired_at.elapsed() <= ttl);
        if self
            .active
            .as_ref()
            .is_some_and(|current| current.created_at.elapsed() > ttl)
        {
            self.retire_active();
        }
    }

    fn retire_active(&mut self) -> Option<ActiveAuth> {
        let active = self.active.take()?;
        if let Some(prompt_message_id) = active.prompt_message_id {
            self.retired.push(RetiredPrompt {
                user_id: active.user_id,
                chat_id: active.chat_id,
                prompt_message_id,
                retired_at: Instant::now(),
            });
        }
        Some(active)
    }
}

/// Coordinates short-lived, provider-specific model authentication sessions.
#[derive(Clone)]
pub struct ModelAuthManager {
    providers: Arc<HashMap<String, Arc<dyn ModelAuthProvider>>>,
    provider_order: Arc<Vec<ProviderInfo>>,
    state: Arc<Mutex<AuthState>>,
    ttl: Duration,
}

impl ModelAuthManager {
    pub(crate) fn new(providers: Vec<Arc<dyn ModelAuthProvider>>) -> Self {
        Self::with_ttl(providers, DEFAULT_AUTH_TTL)
    }

    pub(crate) fn with_ttl(providers: Vec<Arc<dyn ModelAuthProvider>>, ttl: Duration) -> Self {
        let mut by_id = HashMap::new();
        let mut provider_order = Vec::new();
        for provider in providers {
            let info = provider.info();
            if !valid_provider_id(info.id) || by_id.contains_key(info.id) {
                continue;
            }
            provider_order.push(info.clone());
            by_id.insert(info.id.to_string(), provider);
        }
        Self {
            providers: Arc::new(by_id),
            provider_order: Arc::new(provider_order),
            state: Arc::new(Mutex::new(AuthState::default())),
            ttl,
        }
    }

    pub(crate) fn providers(&self) -> Vec<ProviderInfo> {
        self.provider_order.as_ref().clone()
    }

    pub(crate) async fn begin(
        &self,
        provider: &str,
        user_id: i64,
        chat_id: i64,
    ) -> Result<StartedAuth, ModelAuthError> {
        let implementation = self
            .providers
            .get(provider)
            .cloned()
            .ok_or(ModelAuthError::UnknownProvider)?;
        let info = implementation.info();
        let mut state = self.state.lock().await;
        state.clean(self.ttl);
        if state.active.is_some() {
            return Err(ModelAuthError::Busy);
        }

        // Hold the manager lock while the adapter starts. This is rare and
        // short (the Claude URL is printed immediately), and it makes the
        // single-global-session invariant atomic.
        let started = implementation.begin().await?;
        if started.authorization_url.trim().is_empty() {
            return Err(ModelAuthError::MissingAuthorizationUrl);
        }
        state.active = Some(ActiveAuth {
            provider: info.id.to_string(),
            provider_label: info.label.to_string(),
            user_id,
            chat_id,
            prompt_message_id: None,
            created_at: Instant::now(),
            session: started.session,
        });
        Ok(StartedAuth {
            provider: info.id.to_string(),
            provider_label: info.label.to_string(),
            authorization_url: started.authorization_url,
        })
    }

    pub(crate) async fn bind_prompt(
        &self,
        provider: &str,
        user_id: i64,
        chat_id: i64,
        prompt_message_id: i32,
    ) -> bool {
        let mut state = self.state.lock().await;
        state.clean(self.ttl);
        let Some(current) = state.active.as_mut() else {
            return false;
        };
        if current.provider != provider
            || current.user_id != user_id
            || current.chat_id != chat_id
            || current.prompt_message_id.is_some()
        {
            return false;
        }
        current.prompt_message_id = Some(prompt_message_id);
        true
    }

    pub(crate) async fn take_if_match(
        &self,
        user_id: i64,
        chat_id: i64,
        reply_to_message_id: i32,
    ) -> Option<PendingAuth> {
        let mut state = self.state.lock().await;
        state.clean(self.ttl);
        let current = state.active.as_ref()?;
        if current.user_id != user_id
            || current.chat_id != chat_id
            || current.prompt_message_id != Some(reply_to_message_id)
        {
            return None;
        }
        let current = state.retire_active()?;
        Some(PendingAuth {
            provider_label: current.provider_label,
            session: current.session,
        })
    }

    pub(crate) async fn has_active_for(&self, user_id: i64, chat_id: i64) -> bool {
        let mut state = self.state.lock().await;
        state.clean(self.ttl);
        state
            .active
            .as_ref()
            .is_some_and(|current| current.user_id == user_id && current.chat_id == chat_id)
    }

    pub(crate) async fn is_retired_prompt_reply(
        &self,
        user_id: i64,
        chat_id: i64,
        reply_to_message_id: i32,
    ) -> bool {
        let mut state = self.state.lock().await;
        state.clean(self.ttl);
        state.retired.iter().any(|prompt| {
            prompt.user_id == user_id
                && prompt.chat_id == chat_id
                && prompt.prompt_message_id == reply_to_message_id
        })
    }

    pub(crate) async fn cancel(&self, provider: &str, user_id: i64, chat_id: i64) -> bool {
        let mut state = self.state.lock().await;
        state.clean(self.ttl);
        let matches = state.active.as_ref().is_some_and(|current| {
            current.provider == provider && current.user_id == user_id && current.chat_id == chat_id
        });
        if matches {
            state.retire_active();
        }
        matches
    }

    /// Wait for this manager's TTL, then retire exactly the bound prompt if it
    /// is still the active session.
    ///
    /// The identity check matters: an old timer must never retire a newer
    /// login that happens to use the same provider and chat. Returning the
    /// provider label lets the Telegram layer replace the credential-adjacent
    /// URL with a human-readable expiry notice.
    pub(crate) async fn expire_bound_after_ttl(
        &self,
        provider: &str,
        user_id: i64,
        chat_id: i64,
        prompt_message_id: i32,
    ) -> Option<String> {
        tokio::time::sleep(self.ttl).await;
        let mut state = self.state.lock().await;
        let matches = state.active.as_ref().is_some_and(|current| {
            current.provider == provider
                && current.user_id == user_id
                && current.chat_id == chat_id
                && current.prompt_message_id == Some(prompt_message_id)
                && current.created_at.elapsed() >= self.ttl
        });
        if !matches {
            return None;
        }
        state.retire_active().map(|active| active.provider_label)
    }
}

pub(crate) struct PendingAuth {
    pub(crate) provider_label: String,
    session: Box<dyn ModelAuthSession>,
}

impl PendingAuth {
    pub(crate) async fn submit(self, code: &str) -> Result<(), ModelAuthError> {
        let code = validate_code(code)?;
        self.session.submit(code).await
    }
}

struct ClaudeAuthProvider {
    binary: PathBuf,
    start_timeout: Duration,
    completion_timeout: Duration,
}

impl ClaudeAuthProvider {
    fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            start_timeout: Duration::from_secs(20),
            completion_timeout: Duration::from_secs(90),
        }
    }

    #[cfg(test)]
    fn with_timeouts(mut self, start: Duration, completion: Duration) -> Self {
        self.start_timeout = start;
        self.completion_timeout = completion;
        self
    }
}

/// Builds the production model-auth manager with the Claude CLI adapter.
pub fn manager_with_claude(binary: impl Into<PathBuf>) -> ModelAuthManager {
    ModelAuthManager::new(vec![Arc::new(ClaudeAuthProvider::new(binary))])
}

#[async_trait]
impl ModelAuthProvider for ClaudeAuthProvider {
    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            id: "claude",
            label: "Claude",
        }
    }

    async fn begin(&self) -> Result<ProviderStart, ModelAuthError> {
        let mut command = Command::new(&self.binary);
        command
            .args(["auth", "login", "--claudeai"])
            .env("BROWSER", "false")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|_| ModelAuthError::StartFailed)?;
        let stdin = child.stdin.take().ok_or(ModelAuthError::StartFailed)?;
        let mut stdout = child.stdout.take().ok_or(ModelAuthError::StartFailed)?;
        let stderr = child.stderr.take().ok_or(ModelAuthError::StartFailed)?;

        let authorization_url =
            tokio::time::timeout(self.start_timeout, read_authorization_url(&mut stdout))
                .await
                .map_err(|_| ModelAuthError::MissingAuthorizationUrl)??;

        Ok(ProviderStart {
            authorization_url,
            session: Box::new(ClaudeAuthSession {
                binary: self.binary.clone(),
                completion_timeout: self.completion_timeout,
                child,
                stdin: Some(stdin),
                stdout: Some(stdout),
                stderr: Some(stderr),
            }),
        })
    }
}

async fn read_authorization_url(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<String, ModelAuthError> {
    const MAX_CAPTURE: usize = 64 * 1024;
    let mut capture = String::new();
    let mut chunk = [0_u8; 2048];
    while capture.len() < MAX_CAPTURE {
        let read = reader
            .read(&mut chunk)
            .await
            .map_err(|_| ModelAuthError::StartFailed)?;
        if read == 0 {
            break;
        }
        capture.push_str(&String::from_utf8_lossy(&chunk[..read]));
        if let Some(url) = extract_authorization_url(&capture) {
            return Ok(url);
        }
    }
    Err(ModelAuthError::MissingAuthorizationUrl)
}

struct ClaudeAuthSession {
    binary: PathBuf,
    completion_timeout: Duration,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
}

#[async_trait]
impl ModelAuthSession for ClaudeAuthSession {
    async fn submit(mut self: Box<Self>, code: &str) -> Result<(), ModelAuthError> {
        let mut stdin = self.stdin.take().ok_or(ModelAuthError::LoginFailed)?;
        stdin
            .write_all(code.as_bytes())
            .await
            .map_err(|_| ModelAuthError::LoginFailed)?;
        stdin
            .write_all(b"\n")
            .await
            .map_err(|_| ModelAuthError::LoginFailed)?;
        stdin
            .shutdown()
            .await
            .map_err(|_| ModelAuthError::LoginFailed)?;
        drop(stdin);

        // Drain both streams without retaining or logging them. Vendor output
        // may include credential-adjacent diagnostics and is not needed for
        // the user-facing result.
        let stdout_task = self.stdout.take().map(|mut stream| {
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await;
            })
        });
        let stderr_task = self.stderr.take().map(|mut stream| {
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await;
            })
        });

        let status = match tokio::time::timeout(self.completion_timeout, self.child.wait()).await {
            Ok(Ok(status)) => status,
            _ => {
                let _ = self.child.kill().await;
                return Err(ModelAuthError::LoginFailed);
            }
        };
        if let Some(task) = stdout_task {
            let _ = task.await;
        }
        if let Some(task) = stderr_task {
            let _ = task.await;
        }
        if !status.success() {
            return Err(ModelAuthError::LoginFailed);
        }

        let mut verify = Command::new(&self.binary);
        verify
            .args(["auth", "status"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(10), verify.output())
            .await
            .map_err(|_| ModelAuthError::VerificationFailed)?
            .map_err(|_| ModelAuthError::VerificationFailed)?;
        if !output.status.success() {
            return Err(ModelAuthError::VerificationFailed);
        }
        let status: serde_json::Value = serde_json::from_slice(&output.stdout)
            .map_err(|_| ModelAuthError::VerificationFailed)?;
        if status.get("loggedIn").and_then(|v| v.as_bool()) == Some(true) {
            Ok(())
        } else {
            Err(ModelAuthError::VerificationFailed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn command_is_exact_and_accepts_tg_bot_suffix() {
        assert!(parse_model_auth_command("/modelauth"));
        assert!(parse_model_auth_command(" /MODELAUTH@kage_bot "));
        assert!(!parse_model_auth_command("/modelauth claude"));
        assert!(!parse_model_auth_command("/modelauthentication"));
        assert!(!parse_model_auth_command("modelauth"));
    }

    #[test]
    fn callback_round_trips_provider_without_vendor_specific_wire_format() {
        let value = ModelAuthCallback::PickProvider {
            provider: "future-provider".into(),
        };
        assert_eq!(ModelAuthCallback::from_data(&value.to_data()), Some(value));
        assert_eq!(
            ModelAuthCallback::from_data(&ModelAuthCallback::Cancel.to_data()),
            Some(ModelAuthCallback::Cancel)
        );
        assert!(ModelAuthCallback::from_data("ma:p:bad provider").is_none());
        assert!(ModelAuthCallback::from_data("ma:p:").is_none());
    }

    #[test]
    fn url_extraction_strips_terminal_control_sequences() {
        let output = concat!(
            "\u{1b}[2mOpening browser to sign in…\u{1b}[0m\n",
            "\u{1b}]8;;https://claude.com\u{7}",
            "https://claude.com/cai/oauth/authorize?code=true&state=abc",
            "\u{1b}]8;;\u{7}\nPaste code here if prompted >"
        );
        assert_eq!(
            extract_authorization_url(output).as_deref(),
            Some("https://claude.com/cai/oauth/authorize?code=true&state=abc")
        );
        assert!(extract_authorization_url("no login link").is_none());
    }

    struct FakeProvider {
        info: ProviderInfo,
        starts: Arc<AtomicUsize>,
        submitted: Arc<Mutex<Vec<String>>>,
    }

    struct FakeSession {
        submitted: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl ModelAuthSession for FakeSession {
        async fn submit(self: Box<Self>, code: &str) -> Result<(), ModelAuthError> {
            self.submitted.lock().await.push(code.to_string());
            Ok(())
        }
    }

    #[async_trait]
    impl ModelAuthProvider for FakeProvider {
        fn info(&self) -> ProviderInfo {
            self.info.clone()
        }

        async fn begin(&self) -> Result<ProviderStart, ModelAuthError> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            Ok(ProviderStart {
                authorization_url: format!("https://login.example/{}/authorize", self.info.id),
                session: Box::new(FakeSession {
                    submitted: self.submitted.clone(),
                }),
            })
        }
    }

    fn fake_provider(
        id: &'static str,
    ) -> (
        Arc<dyn ModelAuthProvider>,
        Arc<AtomicUsize>,
        Arc<Mutex<Vec<String>>>,
    ) {
        let starts = Arc::new(AtomicUsize::new(0));
        let submitted = Arc::new(Mutex::new(Vec::new()));
        (
            Arc::new(FakeProvider {
                info: ProviderInfo { id, label: id },
                starts: starts.clone(),
                submitted: submitted.clone(),
            }),
            starts,
            submitted,
        )
    }

    #[tokio::test]
    async fn registry_switches_providers_without_changing_orchestrator() {
        let (claude, claude_starts, _) = fake_provider("claude");
        let (codex, codex_starts, _) = fake_provider("codex");
        let manager = ModelAuthManager::new(vec![claude, codex]);
        assert_eq!(
            manager
                .providers()
                .into_iter()
                .map(|p| p.id)
                .collect::<Vec<_>>(),
            vec!["claude", "codex"]
        );
        manager.begin("codex", 10, -100).await.unwrap();
        assert_eq!(claude_starts.load(Ordering::SeqCst), 0);
        assert_eq!(codex_starts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn only_one_global_login_can_be_active() {
        let (provider, starts, _) = fake_provider("claude");
        let manager = ModelAuthManager::new(vec![provider]);
        manager.begin("claude", 10, -100).await.unwrap();
        assert_eq!(
            manager.begin("claude", 20, -100).await.unwrap_err(),
            ModelAuthError::Busy
        );
        assert_eq!(starts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn reply_requires_same_user_chat_and_prompt_then_consumes_once() {
        let (provider, _, submitted) = fake_provider("claude");
        let manager = ModelAuthManager::new(vec![provider]);
        manager.begin("claude", 10, -100).await.unwrap();
        assert!(manager.bind_prompt("claude", 10, -100, 77).await);

        assert!(manager.take_if_match(20, -100, 77).await.is_none());
        assert!(manager.take_if_match(10, -200, 77).await.is_none());
        assert!(manager.take_if_match(10, -100, 88).await.is_none());

        let pending = manager.take_if_match(10, -100, 77).await.unwrap();
        pending.submit("one-time-code").await.unwrap();
        assert!(manager.take_if_match(10, -100, 77).await.is_none());
        assert_eq!(&*submitted.lock().await, &["one-time-code"]);
    }

    #[tokio::test]
    async fn active_user_is_detectable_so_wrong_reply_never_reaches_llm() {
        let (provider, _, _) = fake_provider("claude");
        let manager = ModelAuthManager::new(vec![provider]);
        manager.begin("claude", 10, -100).await.unwrap();
        assert!(manager.has_active_for(10, -100).await);
        assert!(!manager.has_active_for(20, -100).await);
        assert!(!manager.has_active_for(10, -200).await);
    }

    #[tokio::test]
    async fn consumed_prompt_becomes_a_tombstone_for_duplicate_codes() {
        let (provider, _, _) = fake_provider("claude");
        let manager = ModelAuthManager::new(vec![provider]);
        manager.begin("claude", 10, -100).await.unwrap();
        manager.bind_prompt("claude", 10, -100, 77).await;
        let _pending = manager.take_if_match(10, -100, 77).await.unwrap();
        assert!(manager.is_retired_prompt_reply(10, -100, 77).await);
        assert!(!manager.is_retired_prompt_reply(20, -100, 77).await);
    }

    #[tokio::test]
    async fn expired_prompt_becomes_a_tombstone_for_late_codes() {
        let (provider, _, _) = fake_provider("claude");
        let manager = ModelAuthManager::with_ttl(vec![provider], Duration::from_millis(20));
        manager.begin("claude", 10, -100).await.unwrap();
        manager.bind_prompt("claude", 10, -100, 77).await;
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert!(manager.is_retired_prompt_reply(10, -100, 77).await);
    }

    #[tokio::test]
    async fn expired_session_is_removed_and_a_new_provider_can_start() {
        let (provider, starts, _) = fake_provider("claude");
        let manager = ModelAuthManager::with_ttl(vec![provider], Duration::from_millis(20));
        manager.begin("claude", 10, -100).await.unwrap();
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert!(manager.take_if_match(10, -100, 77).await.is_none());
        manager.begin("claude", 20, -100).await.unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn bound_prompt_can_be_claimed_once_by_its_own_ttl_timer() {
        let (provider, _, _) = fake_provider("claude");
        let manager = ModelAuthManager::with_ttl(vec![provider], Duration::from_millis(20));
        manager.begin("claude", 10, -100).await.unwrap();
        assert!(manager.bind_prompt("claude", 10, -100, 77).await);

        assert_eq!(
            manager.expire_bound_after_ttl("claude", 10, -100, 77).await.as_deref(),
            Some("claude"),
            "the timer needs the provider label so it can replace the URL with an expiry notice"
        );
        assert!(!manager.has_active_for(10, -100).await);
        assert_eq!(
            manager.expire_bound_after_ttl("claude", 10, -100, 77).await,
            None,
            "a stale timer must not retire a later session or edit the prompt twice"
        );
    }

    /// Call-site guard: a correct state machine is useless if Telegram leaves
    /// the credential-adjacent URL message untouched after the session ends.
    #[test]
    fn telegram_replaces_the_authorization_url_on_every_terminal_path() {
        let src = include_str!("teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        assert!(
            body.contains("replace_model_auth_prompt("),
            "the URL prompt must be edited or deleted after submit; sending a separate success message leaves the old URL behind"
        );
        let helper_start = body
            .find("async fn replace_model_auth_prompt")
            .expect("URL scrub helper");
        let helper_tail = &body[helper_start..];
        let helper_end = helper_tail
            .find("async fn handle_message(")
            .unwrap_or(helper_tail.len());
        let helper = &helper_tail[..helper_end];
        assert!(
            helper.contains(".edit(") && helper.contains(".delete("),
            "the helper must replace the URL and fall back to deletion, not merely return success"
        );
        assert!(
            body.matches("replace_model_auth_prompt(").count() >= 5,
            "definition plus code-delete failure, verifying, terminal result, and timeout paths must all be wired"
        );
        assert!(
            body.contains("expire_bound_after_ttl("),
            "an abandoned login must scrub its URL after TTL without waiting for another inbound message"
        );
        assert!(
            body.contains("正在驗證") && body.contains("已重新登入並驗證成功"),
            "the same prompt should move from URL → verifying → terminal result"
        );
    }

    #[tokio::test]
    async fn code_rejects_empty_multiline_and_oversized_secrets() {
        let (provider, _, submitted) = fake_provider("claude");
        for bad in ["", "   ", "first\nsecond", "first\rsecond"] {
            let manager = ModelAuthManager::new(vec![provider.clone()]);
            manager.begin("claude", 10, -100).await.unwrap();
            manager.bind_prompt("claude", 10, -100, 77).await;
            let pending = manager.take_if_match(10, -100, 77).await.unwrap();
            assert_eq!(
                pending.submit(bad).await.unwrap_err(),
                ModelAuthError::InvalidCode
            );
        }
        let manager = ModelAuthManager::new(vec![provider]);
        manager.begin("claude", 10, -100).await.unwrap();
        manager.bind_prompt("claude", 10, -100, 77).await;
        let pending = manager.take_if_match(10, -100, 77).await.unwrap();
        assert_eq!(
            pending.submit(&"x".repeat(4097)).await.unwrap_err(),
            ModelAuthError::InvalidCode
        );
        assert!(submitted.lock().await.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_adapter_drives_login_and_verifies_status() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("fake-claude");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
if [ "$1" = "auth" ] && [ "$2" = "login" ]; then
  echo 'Opening browser to sign in...'
  echo 'https://claude.com/cai/oauth/authorize?state=test'
  printf 'Paste code here if prompted > '
  IFS= read -r code
  [ "$code" = "good-code" ] || exit 1
  exit 0
fi
if [ "$1" = "auth" ] && [ "$2" = "status" ]; then
  echo '{"loggedIn":true,"authMethod":"claude.ai"}'
  exit 0
fi
exit 2
"#,
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&bin).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&bin, permissions).unwrap();

        let provider = ClaudeAuthProvider::new(&bin)
            .with_timeouts(Duration::from_secs(2), Duration::from_secs(2));
        let start = provider.begin().await.unwrap();
        assert!(start.authorization_url.contains("state=test"));
        start.session.submit("good-code").await.unwrap();
    }

    #[test]
    fn telegram_callsite_intercepts_secret_before_logs_and_pipeline() {
        let src = include_str!("teloxide_runner.rs");
        let handler = src.find("async fn handle_message").unwrap();
        let body = &src[handler..src.find("async fn dispatch_inbound_unit").unwrap()];
        let intercept = body
            .find("model_auth.take_if_match")
            .expect("auth code reply must be intercepted in handle_message");
        let delete = body[intercept..]
            .find(".delete(")
            .map(|i| intercept + i)
            .expect("secret TG message must be deleted");
        let submit = body[intercept..]
            .find("pending.submit")
            .map(|i| intercept + i)
            .expect("intercept must submit to provider session");
        let normal_pending = body.find("pending_prompts").unwrap();
        let dispatch = body.find("dispatch_inbound_unit").unwrap();

        assert!(
            intercept < normal_pending,
            "auth reply must win over generic prompts"
        );
        assert!(
            delete < submit,
            "do not submit a code that remains visible in TG"
        );
        assert!(
            submit < dispatch,
            "auth code must never enter the LLM pipeline"
        );
        assert!(
            body.contains("model_auth.has_active_for"),
            "while login is active, an accidental non-reply from that user must be swallowed"
        );
        assert!(
            body.contains("model_auth.is_retired_prompt_reply"),
            "duplicate or late replies to an auth prompt must not fall into the LLM"
        );
    }

    #[test]
    fn auth_callback_is_registered_user_not_owner_only() {
        let src = include_str!("teloxide_runner.rs");
        let handler = src.find("async fn handle_callback_query").unwrap();
        let body = &src[handler..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let auth = body
            .find("ModelAuthCallback::from_data")
            .expect("model auth callback must be handled");
        let owner_wall = body
            .find("if !is_owner(chat_id, user_id, &services)")
            .expect("existing owner-only wall must remain");
        assert!(
            auth < owner_wall,
            "model auth is open to owner + partner, so it must run before the owner-only callback wall"
        );
    }

    #[test]
    fn command_is_registered_for_owner_and_partner() {
        let src = include_str!("../main.rs");
        assert!(
            src.contains("commands::owner_menu()") && src.contains("commands::member_menu()"),
            "main.rs must build both TG menus from the command table"
        );
        let name = crate::bot::commands::CommandId::Modelauth.name();
        assert!(crate::bot::commands::owner_menu().iter().any(|(n, _)| *n == name), "/modelauth must be in both menus");
        assert!(crate::bot::commands::member_menu().iter().any(|(n, _)| *n == name), "/modelauth must be in both menus");
    }
}
