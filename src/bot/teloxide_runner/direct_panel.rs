//! Optional deployment-owned quick actions. The agent's menu.yaml, prompts,
//! incoming text and callback payloads can never supply executable commands.
use super::{
    BotServices, CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup, LoadedAgent, Message,
    RoleSpec, menu_agent_for_thread, send_menu_notice,
};
use crate::bot::outbound::Tg;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use std::{
    collections::HashMap,
    fs,
    os::unix::fs::MetadataExt,
    path::Path,
    process::Stdio,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};
use teloxide::prelude::*;

type Key = (i64, Option<i32>, i32);
const EXPIRED: &str = "選單已失效或無權操作，請重新開 /menu。";
const TTL: Duration = Duration::from_secs(crate::bot::menu::EXPIRY_SECS as u64);
static ACTIVE: LazyLock<Mutex<Store>> = LazyLock::new(Default::default);

#[derive(Deserialize, PartialEq, Clone, Copy, Default)]
#[serde(rename_all = "lowercase")]
enum Adapter {
    #[default]
    Python,
    Native,
}

#[derive(Deserialize, PartialEq, Clone)]
#[serde(deny_unknown_fields)]
struct Panel {
    #[serde(default)]
    adapter: Adapter,
    agent: String,
    roles: Vec<String>,
    pages: HashMap<String, Page>,
}
#[derive(Deserialize, PartialEq, Clone)]
#[serde(deny_unknown_fields)]
struct Page {
    title: String,
    rows: Vec<Vec<(String, String)>>,
}

// Only the operator can opt in. Never follow agent-provided paths.
fn trusted(path: &Path, dir: bool) -> Result<fs::Metadata, ()> {
    let m = fs::symlink_metadata(path).map_err(|_| ())?;
    let right_kind = if dir { m.is_dir() } else { m.is_file() };
    // SAFETY: geteuid takes no arguments and cannot fail.
    (right_kind && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o022 == 0)
        .then_some(m)
        .ok_or(())
}

fn valid_id(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

fn load(data: &Path, agent: &str) -> Result<Option<Panel>, ()> {
    let root = data.join("quick-panel");
    match fs::symlink_metadata(&root) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => trusted(&root, true)?,
    };
    let file = root.join("panel.json");
    trusted(&file, false)?;
    let p: Panel = serde_json::from_slice(&fs::read(file).map_err(|_| ())?).map_err(|_| ())?;
    if p.agent != agent {
        return Ok(None);
    }
    if !p.pages.contains_key("main") || p.pages.len() > 32 || !p.roles.iter().all(|s| valid_id(s)) {
        return Err(());
    }
    for page in p.pages.values() {
        if !(1..=20).contains(&page.rows.len()) {
            return Err(());
        }
        for row in &page.rows {
            if !(1..=3).contains(&row.len()) {
                return Err(());
            }
            for (label, id) in row {
                let known = match id.strip_prefix('#') {
                    Some(dest) => p.pages.contains_key(dest),
                    None => valid_id(id),
                };
                if !known || label.trim().is_empty() {
                    return Err(());
                }
            }
        }
    }
    Ok(Some(p))
}

impl Panel {
    fn authorize(
        &self,
        roles: &HashMap<String, RoleSpec>,
        allowed: &[String],
        chat: i64,
        user: i64,
    ) -> Option<String> {
        // Exact accounts only. Group-wide role fallbacks are never operators.
        let crate::bot::RoleResolution::Known { name, .. } =
            crate::bot::resolve_role(chat, Some(user), roles)
        else {
            return None;
        };
        (roles.get(&name)?.user_id == Some(user)
            && allowed.contains(&name)
            && self.roles.contains(&name))
        .then_some(name)
    }

    fn view(&self, page: &str) -> Option<View> {
        let mut bytes = [0u8; 16];
        SystemRandom::new().fill(&mut bytes).ok()?;
        let nonce = u128::from_le_bytes(bytes);
        let actions = self
            .pages
            .get(page)?
            .rows
            .iter()
            .flatten()
            .map(|(_, id)| id.clone())
            .collect();
        Some(View {
            panel: self.clone(),
            page: page.into(),
            nonce,
            actions,
        })
    }
}

struct View {
    panel: Panel,
    page: String,
    nonce: u128,
    actions: Vec<String>,
}
impl View {
    fn key(&self, index: usize) -> String {
        format!("panel:{:032x}:{}", self.nonce, index)
    }
    fn keyboard(&self) -> InlineKeyboardMarkup {
        let mut n = 0;
        InlineKeyboardMarkup::new(
            self.panel.pages[&self.page]
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|(label, _)| {
                            let b = InlineKeyboardButton::callback(label, self.key(n));
                            n += 1;
                            b
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>(),
        )
    }
}
#[derive(Default)]
struct Store(HashMap<Key, (View, Instant)>);
impl Store {
    fn put(&mut self, key: Key, view: View, now: Instant) {
        self.0.retain(|_, (_, t)| now.duration_since(*t) < TTL);
        self.0.insert(key, (view, now));
    }
    // Claim the entire visible keyboard before doing I/O. A new render
    // creates fresh tokens. Concurrent and replayed presses fail closed.
    fn take(
        &mut self,
        key: Key,
        data: &str,
        panel: &Panel,
        now: Instant,
    ) -> Option<(String, String)> {
        let (v, t) = self.0.get(&key)?;
        if now.duration_since(*t) >= TTL || &v.panel != panel {
            return None;
        }
        let index = data.rsplit_once(':')?.1.parse::<usize>().ok()?;
        if v.key(index) != data {
            return None;
        }
        let result = (v.page.clone(), v.actions.get(index)?.clone());
        self.0.remove(&key);
        Some(result)
    }
}

impl Panel {
    async fn invoke(&self, data: &Path, role: &str, action: &str) -> Result<String, ()> {
        let root = data.join("quick-panel");
        trusted(&root, true)?;
        // A failed adapter may have completed a write. Never try the other backend.
        let mut cmd = match self.adapter {
            Adapter::Python => {
                let file = root.join("control.py");
                trusted(&file, false)?;
                let mut cmd = tokio::process::Command::new("/usr/bin/python3");
                cmd.args(["-I", "-B"])
                    .arg(fs::canonicalize(file).map_err(|_| ())?);
                cmd
            }
            Adapter::Native => {
                let file = root.join("control");
                let mode = trusted(&file, false)?.mode();
                if mode & 0o6100 != 0o100 {
                    return Err(());
                }
                tokio::process::Command::new(fs::canonicalize(file).map_err(|_| ())?)
            }
        };
        cmd.env_clear()
            .current_dir("/")
            .args([role, action])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(12), cmd.output())
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
        if !output.status.success() || output.stdout.len() > 3000 {
            return Err(());
        }
        let text = String::from_utf8(output.stdout).map_err(|_| ())?;
        let text = text.trim();
        if text.is_empty() {
            return Err(());
        }
        Ok(text.to_owned())
    }
}

fn access(
    s: &Arc<BotServices>,
    m: &Message,
    a: &LoadedAgent,
    uid: i64,
) -> Result<Option<(Panel, String)>, ()> {
    let Some(p) = load(&s.data_dir, &a.handle.name)? else {
        return Ok(None);
    };
    let role = p
        .authorize(&s.roles, &a.boundary.allowed_roles, m.chat.id.0, uid)
        .ok_or(())?;
    Ok(Some((p, role)))
}

fn id(m: &Message) -> Key {
    (m.chat.id.0, m.thread_id, m.id.0)
}

pub(super) async fn open(bot: &Tg, s: &Arc<BotServices>, m: &Message, a: &LoadedAgent) -> bool {
    let uid = m.from().map(|u| u.id.0 as i64).unwrap_or_default();
    let view = match access(s, m, a, uid) {
        Ok(None) => return false,
        Ok(Some((p, _))) if m.sender_chat().is_none() && m.from().is_some_and(|u| !u.is_bot) => {
            p.view("main")
        }
        _ => None,
    };
    let Some(view) = view else {
        send_menu_notice(bot, m, "面板暫時無法使用或帳號未授權。".into()).await;
        return true;
    };
    let mut req = bot
        .send(m.chat.id, view.panel.pages["main"].title.clone())
        .reply_markup(view.keyboard());
    if let Some(tid) = m.thread_id {
        req = req.message_thread_id(tid)
    }
    if let Ok(sent) = req.await {
        ACTIVE.lock().unwrap().put(id(&sent), view, Instant::now());
    }
    true
}

fn claim(s: &Arc<BotServices>, q: &CallbackQuery) -> Option<(Panel, String, String, String)> {
    let m = q.message.as_ref()?;
    if q.from.is_bot {
        return None;
    }
    let a = menu_agent_for_thread(s, m.thread_id)?;
    let (p, role) = access(s, m, a, q.from.id.0 as i64).ok()??;
    let (page, action) = ACTIVE
        .lock()
        .ok()?
        .take(id(m), q.data.as_deref()?, &p, Instant::now())?;
    Some((p, role, page, action))
}

pub(super) async fn press(bot: &Tg, s: &Arc<BotServices>, q: &CallbackQuery) {
    let (Some(m), Some((p, role, page, action))) = (q.message.as_ref(), claim(s, q)) else {
        let _ = bot.answer_callback_query(q.id.clone()).text(EXPIRED).await;
        return;
    };
    let ack = bot.answer_callback_query(q.id.clone());
    let run = async {
        if let Some(dest) = action.strip_prefix('#') {
            return (dest.to_owned(), String::new());
        }
        let text = p
            .invoke(&s.data_dir, &role, &action)
            .await
            .unwrap_or_else(|_| "無法確認操作結果，請查看原裝置，未自動重送。".into());
        (page, text)
    };
    let (_, (next, status)) = tokio::join!(tokio::time::timeout(Duration::from_secs(2), ack), run);
    let Some(view) = p.view(&next) else { return };
    let body = format!("{}\n{}", p.pages[&next].title, status)
        .trim_end()
        .to_owned();
    if bot
        .edit(m.chat.id, m.id, &body)
        .reply_markup(view.keyboard())
        .await
        .is_ok()
    {
        ACTIVE.lock().unwrap().put(id(m), view, Instant::now());
    } else {
        send_menu_notice(bot, m, format!("{body}\n請重新開 /menu。")).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    fn config(dir: &std::path::Path) -> Panel {
        let root = dir.join("quick-panel");
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            root.join("panel.json"),
            r##"{
            "agent":"desk","roles":["a","b"],
            "pages":{"main":{"title":"Menu","rows":[[["Details","#detail"],["Read","read"]]]},
                     "detail":{"title":"Details","rows":[[["Return","#main"]]]}}}"##,
        )
        .unwrap();
        std::fs::write(
            root.join("control.py"),
            "import sys\nprint('|'.join(sys.argv[1:]))\n",
        )
        .unwrap();
        load(dir, "desk").unwrap().unwrap()
    }
    #[test]
    fn opt_in_is_bound_to_deployment_and_topic() {
        let d = tempfile::tempdir().unwrap();
        assert!(load(d.path(), "desk").unwrap().is_none());
        let p = config(d.path());
        assert!(load(d.path(), "other").unwrap().is_none());
        assert_eq!(p.pages.len(), 2);
        let file = d.path().join("quick-panel/panel.json");
        let raw = std::fs::read_to_string(&file).unwrap();
        for bad in ["--audit", "a;b", "/path", "#missing", "", "A\nB"] {
            std::fs::write(&file, raw.replace("\"read\"", &format!("{bad:?}"))).unwrap();
            assert!(load(d.path(), "desk").is_err(), "{bad}");
        }
        std::fs::write(&file, raw).unwrap();
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(load(d.path(), "desk").is_err());
    }
    #[test]
    fn only_named_members_in_scope_may_share() {
        let d = tempfile::tempdir().unwrap();
        let p = config(d.path());
        let mut roles = HashMap::new();
        for (name, uid) in [
            ("a", Some(11)),
            ("b", Some(12)),
            ("c", Some(13)),
            ("any", None),
        ] {
            roles.insert(
                name.to_string(),
                RoleSpec {
                    chat_id: -7,
                    user_id: uid,
                    ..Default::default()
                },
            );
        }
        let allowed = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        assert_eq!(p.authorize(&roles, &allowed, -7, 11).as_deref(), Some("a"));
        assert_eq!(p.authorize(&roles, &allowed, -7, 12).as_deref(), Some("b"));
        assert!(p.authorize(&roles, &allowed, -7, 13).is_none());
        assert!(p.authorize(&roles, &allowed, -8, 11).is_none());
        assert!(p.authorize(&roles, &[], -7, 11).is_none());
        let mut broad = p;
        broad.roles.push("any".into());
        assert!(broad.authorize(&roles, &allowed, -7, 14).is_none());
    }
    #[test]
    fn current_message_only_once_within_ttl() {
        let d = tempfile::tempdir().unwrap();
        let p = config(d.path());
        let mut store = Store::default();
        let k = (-9, Some(2), 3);
        let view = p.view("main").unwrap();
        let key = view.key(1);
        assert!(key.len() <= 64);
        let now = Instant::now();
        store.put(k, view, now);
        for wrong in [
            (-8, Some(2), 3),
            (-9, None, 3),
            (-9, Some(3), 3),
            (-9, Some(2), 4),
        ] {
            assert!(store.take(wrong, &key, &p, now).is_none());
        }
        let mut changed = p.clone();
        changed.roles.clear();
        assert!(store.take(k, &key, &changed, now).is_none());
        assert!(store.take(k, "panel:bogus:0", &p, now).is_none());
        assert_eq!(
            store.take(k, &key, &p, now).unwrap(),
            ("main".into(), "read".into())
        );
        assert!(store.take(k, &key, &p, now).is_none());
        let view = p.view("main").unwrap();
        let fresh = view.key(0);
        store.put(k, view, now);
        assert!(store.take(k, &key, &p, now).is_none());
        assert_eq!(store.take(k, &fresh, &p, now).unwrap().1, "#detail");
        let view = p.view("main").unwrap();
        let expired = view.key(0);
        store.put(k, view, now);
        assert!(
            store
                .take(k, &expired, &p, now + Duration::from_secs(300))
                .is_none()
        );
    }
    #[test]
    fn adapter_is_an_explicit_closed_choice_and_part_of_the_claim() {
        let d = tempfile::tempdir().unwrap();
        let old = config(d.path());
        let path = d.path().join("quick-panel/panel.json");
        let mut spec: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let now = Instant::now();
        let mut store = Store::default();
        let view = old.view("main").unwrap();
        let button = view.key(1);
        let key = (1, None, 2);
        store.put(key, view, now);
        for bad in ["sh", "/bin/sh", "../external", ""] {
            spec["adapter"] = bad.into();
            fs::write(&path, spec.to_string()).unwrap();
            assert!(load(d.path(), "desk").is_err());
        }
        spec["adapter"] = "native".into();
        fs::write(&path, spec.to_string()).unwrap();
        let native = load(d.path(), "desk").unwrap().unwrap();
        assert!(store.take(key, &button, &native, now).is_none());
    }

    #[tokio::test]
    async fn native_runs_only_the_fixed_private_entry_and_never_falls_back() {
        let d = tempfile::tempdir().unwrap();
        let mut p = config(d.path());
        p.adapter = Adapter::Native;
        let root = d.path().join("quick-panel");
        let file = root.join("control");
        // control.py is functional throughout. Any implicit fallback would succeed.
        assert!(p.invoke(d.path(), "b", "read").await.is_err());
        std::os::unix::fs::symlink("/bin/echo", &file).unwrap();
        assert!(p.invoke(d.path(), "b", "read").await.is_err());
        fs::remove_file(&file).unwrap();
        fs::copy("/bin/echo", &file).unwrap();
        for mode in [0o600, 0o722, 0o4700, 0o2700] {
            fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
            assert!(p.invoke(d.path(), "b", "read").await.is_err());
        }
        fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(p.invoke(d.path(), "b", "read").await.unwrap(), "b read");
        fs::copy("/bin/false", &file).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(p.invoke(d.path(), "b", "read").await.is_err());
    }

    #[tokio::test]
    async fn native_output_is_limited_in_bytes_before_trimming() {
        let d = tempfile::tempdir().unwrap();
        let mut p = config(d.path());
        p.adapter = Adapter::Native;
        let file = d.path().join("quick-panel/control");
        fs::copy("/bin/echo", &file).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
        // echo writes the role, one separator, the action, and a newline.
        let exact = "a".repeat(2997);
        assert_eq!(
            p.invoke(d.path(), "b", &exact).await.unwrap(),
            format!("b {exact}")
        );
        assert!(p.invoke(d.path(), "b", &"a".repeat(2998)).await.is_err());
        assert!(p.invoke(d.path(), "b", &" ".repeat(2998)).await.is_err());
        // Non-ASCII output is measured as UTF-8 bytes, rather than characters.
        assert!(p.invoke(d.path(), "b", &"界".repeat(1000)).await.is_err());
    }

    #[tokio::test]
    async fn adapter_has_two_fixed_arguments_and_fails_closed() {
        let d = tempfile::tempdir().unwrap();
        let p = config(d.path());
        assert_eq!(p.invoke(d.path(), "b", "read").await.unwrap(), "b|read");
        let file = d.path().join("quick-panel/control.py");
        std::fs::write(&file, "print('discard me')\nraise SystemExit(1)").unwrap();
        assert!(p.invoke(d.path(), "b", "read").await.is_err());
        std::fs::write(&file, "print('ok')").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(p.invoke(d.path(), "b", "read").await.is_err());
    }
    #[tokio::test]
    async fn second_member_can_claim_the_first_members_card_without_a_prompt() {
        let tg = Tg::new(Bot::new("123456:test-token"));
        let (mut services, data) = super::super::handler_container_tests::smoke_services(&tg);
        let panel = config(data.path());
        let s = Arc::get_mut(&mut services).unwrap();
        s.agents.push(LoadedAgent {
            handle: crate::agents::AgentHandle {
                name: "desk".into(),
                repo_path: data.path().join("unused"),
            },
            boundary: crate::config::BoundarySpec {
                allowed_roles: panel.roles.clone(),
                cannot_share_with: vec![],
                allowed_skills: None,
            },
            persistent_session: false,
            routing: crate::config::AgentRouting::default(),
            thread_id: 15,
        });
        for (name, user) in [("a", 11), ("b", 12)] {
            s.roles.insert(
                name.to_owned(),
                RoleSpec {
                    chat_id: -7,
                    user_id: Some(user),
                    ..Default::default()
                },
            );
        }
        let m: Message = serde_json::from_value(serde_json::json!({
            "message_id": 31, "message_thread_id": 15, "date": 1,
            "chat": {"id": -7, "type": "supergroup", "title": "Desk"}, "text": "Menu"
        }))
        .unwrap();
        let agent = menu_agent_for_thread(&services, m.thread_id).unwrap();
        let (p, who) = access(&services, &m, agent, 11).unwrap().unwrap();
        assert_eq!(who, "a");
        let view = p.view("main").unwrap();
        let button = view.key(1);
        ACTIVE.lock().unwrap().put(id(&m), view, Instant::now());
        let query = |user: i64, bot: bool| -> CallbackQuery {
            serde_json::from_value(serde_json::json!({
                "id": "pick", "chat_instance":"desk", "data": button, "message":m,
                "from":{"id":user,"is_bot":bot,"first_name":"user"}
            }))
            .unwrap()
        };
        assert!(claim(&services, &query(14, false)).is_none());
        assert!(claim(&services, &query(12, true)).is_none());
        let (_, role, page, action) = claim(&services, &query(12, false)).unwrap();
        assert_eq!(page, "main");
        assert_eq!(
            p.invoke(data.path(), &role, &action).await.unwrap(),
            "b|read"
        );
        assert!(claim(&services, &query(11, false)).is_none());
    }
    #[test]
    fn never_queue_a_press_during_restart() {
        assert!(crate::bot::restart_gate::callback_refused("panel:abc:1").is_some());
    }
}
