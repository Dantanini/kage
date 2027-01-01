//! Service tests against a real listener on 127.0.0.1:0.

// Source scanners elsewhere in the crate stop reading a file at the marker
// below. The fixtures here use paths, routes and a raw test bot that those
// scanners flag in production code, so it has to come before all of them.
#[cfg(test)]
use super::*;

use std::sync::atomic::AtomicBool;
use std::sync::Mutex as StdMutex;

const TOKEN: &str = "123456:TEST-TOKEN";
const OWNER_ID: i64 = 50;
const MEMBER_ID: i64 = 60;
const STRANGER_ID: i64 = 70;
/// Full access, but not a role the main agent serves.
const VISITOR_ID: i64 = 75;
/// Listed by the main agent and also on its do-not-share list.
const BARRED_ID: i64 = 76;

const LIST: &str = "---\ntitle: open items\n---\n# Open\n\n## Due\n- pay the water bill\n- renew the library card\n\n## Later\n- water the plants\n\n## Decide\n- pick a paint colour\n";

fn roles() -> HashMap<String, RoleSpec> {
    let mut roles = HashMap::new();
    roles.insert(
        "owner".to_string(),
        RoleSpec { chat_id: -42, user_id: Some(OWNER_ID), full_access: true, ..Default::default() },
    );
    roles.insert(
        "member".to_string(),
        RoleSpec { chat_id: -42, user_id: Some(MEMBER_ID), full_access: false, ..Default::default() },
    );
    for (name, id) in [("visitor", VISITOR_ID), ("barred", BARRED_ID)] {
        roles.insert(
            name.to_string(),
            RoleSpec { chat_id: -42, user_id: Some(id), full_access: true, ..Default::default() },
        );
    }
    roles
}

/// The main agent: serves owner, member and barred — and bars barred.
fn desk(repo: &std::path::Path) -> LoadedAgent {
    LoadedAgent {
        handle: crate::agents::AgentHandle { name: "desk".into(), repo_path: repo.to_path_buf() },
        boundary: crate::config::BoundarySpec {
            allowed_roles: vec!["owner".into(), "member".into(), "barred".into()],
            cannot_share_with: vec!["barred".into()],
            allowed_skills: None,
        },
        persistent_session: false,
        routing: Default::default(),
        thread_id: 7,
    }
}

/// Stands in for the topic: keeps what was delivered, can be made to fail,
/// and notes whether the result was already on disk when it was called.
#[derive(Default)]
struct Recorder {
    delivered: StdMutex<Vec<(String, String)>>,
    fail: AtomicBool,
    /// How long a delivery takes, in milliseconds.
    slow_ms: AtomicU64,
    data_dir: StdMutex<Option<PathBuf>>,
    received_row_first: AtomicBool,
    /// Make the results file unwritable (a directory in its place) during
    /// the next delivery, so its outcome cannot be written.
    lose_the_file: AtomicBool,
}

#[async_trait::async_trait]
impl Deliver for Recorder {
    async fn deliver(&self, member: &Member, text: &str) -> anyhow::Result<()> {
        let slow = self.slow_ms.load(Ordering::SeqCst);
        if slow > 0 {
            tokio::time::sleep(Duration::from_millis(slow)).await;
        }
        if let Some(dir) = self.data_dir.lock().unwrap().as_ref() {
            let raw = std::fs::read_to_string(results::path(dir)).unwrap_or_default();
            let last_is_received = raw.lines().last().is_some_and(|l| l.contains(r#""state":"received""#));
            self.received_row_first.store(last_is_received, Ordering::SeqCst);
        }
        if self.lose_the_file.swap(false, Ordering::SeqCst) {
            let file = results::path(self.data_dir.lock().unwrap().as_ref().unwrap());
            std::fs::rename(&file, file.with_extension("aside")).unwrap();
            std::fs::create_dir(&file).unwrap();
        }
        if self.fail.load(Ordering::SeqCst) {
            bail!("topic unreachable")
        }
        self.delivered.lock().unwrap().push((member.role.clone(), text.to_string()));
        Ok(())
    }
}

struct Harness {
    addr: SocketAddr,
    settings: Settings,
    recorder: Arc<Recorder>,
    data: tempfile::TempDir,
    repo: tempfile::TempDir,
}

impl Harness {
    /// A new service over the same data and list, as after a restart.
    async fn restart(&mut self) {
        let service = Service::new(
            self.settings.clone(),
            roles(),
            self.data.path().to_path_buf(),
            desk(self.repo.path()),
            auth::Verifier::from_bot_token(TOKEN),
            self.recorder.clone(),
        );
        self.addr = listen(service).await.unwrap();
    }

    /// Put the results file back where [`Recorder`] moved it from.
    fn find_the_file(&self) {
        let file = results::path(self.data.path());
        std::fs::remove_dir(&file).unwrap();
        std::fs::rename(file.with_extension("aside"), &file).unwrap();
    }

    fn delivered(&self) -> Vec<(String, String)> {
        self.recorder.delivered.lock().unwrap().clone()
    }

    fn rows(&self) -> Vec<results::Row> {
        std::fs::read_to_string(results::path(self.data.path()))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// Item ids by text, read through the API as the owner.
    async fn id_of(&self, text: &str) -> String {
        let (status, body) = get(self, "/api/checklist", Some(&sign_in(OWNER_ID))).await;
        assert_eq!(status, 200, "{body}");
        let body: Value = serde_json::from_str(&body).unwrap();
        body["sections"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|s| s["items"].as_array().unwrap().iter())
            .find(|i| i["text"] == text)
            .unwrap_or_else(|| panic!("{text} is not on the list: {body}"))["id"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

async fn harness() -> Harness {
    harness_with(|_| {}).await
}

async fn harness_with(tweak: impl FnOnce(&mut Settings)) -> Harness {
    let data = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join("memory")).unwrap();
    std::fs::write(repo.path().join("memory/open-items.md"), LIST).unwrap();
    let mut settings = Settings {
        enabled: true,
        port: 0,
        checklist_file: Some("memory/open-items.md".into()),
        checklist_sections: vec!["Due".into(), "Decide".into()],
        ..Default::default()
    };
    tweak(&mut settings);
    let recorder = Arc::new(Recorder::default());
    *recorder.data_dir.lock().unwrap() = Some(data.path().to_path_buf());
    let service = Service::new(
        settings.clone(),
        roles(),
        data.path().to_path_buf(),
        desk(repo.path()),
        auth::Verifier::from_bot_token(TOKEN),
        recorder.clone(),
    );
    let addr = listen(service).await.unwrap();
    Harness { addr, settings, recorder, data, repo }
}

fn sign_in(user_id: i64) -> String {
    sign_in_at(user_id, Utc::now().timestamp())
}

fn sign_in_at(user_id: i64, at: i64) -> String {
    let user = format!(r#"{{"id":{user_id},"first_name":"T","username":"user_{user_id}"}}"#);
    auth::sign_for_tests(TOKEN, &[("auth_date", &at.to_string()), ("user", &user)])
}

fn client() -> reqwest11::Client {
    crate::http::telegram_client_builder().no_proxy().timeout(Duration::from_secs(10)).build().unwrap()
}

async fn get(h: &Harness, path: &str, init_data: Option<&str>) -> (u16, String) {
    let mut request = client().get(format!("http://{}{path}", h.addr));
    if let Some(init_data) = init_data {
        request = request.header(INIT_DATA_HEADER, init_data);
    }
    let response = request.send().await.unwrap();
    (response.status().as_u16(), response.text().await.unwrap())
}

async fn post(h: &Harness, path: &str, init_data: Option<&str>, body: Value) -> (u16, Value) {
    post_raw(h, path, init_data, "application/json", body.to_string()).await
}

async fn post_raw(h: &Harness, path: &str, init_data: Option<&str>, kind: &str, body: String) -> (u16, Value) {
    let mut request = client().post(format!("http://{}{path}", h.addr)).header("content-type", kind).body(body);
    if let Some(init_data) = init_data {
        request = request.header(INIT_DATA_HEADER, init_data);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let text = response.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

// ── the page and who may read ───────────────────────────────────────────

#[tokio::test]
async fn the_page_is_a_shell_with_no_list_in_it() {
    let h = harness().await;
    let (status, body) = get(&h, "/", None).await;
    assert_eq!(status, 200);
    assert!(body.contains("<html"));
    assert!(!body.contains("water bill") && !body.contains("paint colour"), "the page must not carry data");
    let (status, body) = get(&h, "/api/health", None).await;
    assert_eq!((status, body.as_str()), (200, r#"{"ok":true}"#));
    assert_eq!(get(&h, "/api/unknown", Some(&sign_in(OWNER_ID))).await.0, 404);
    assert_eq!(get(&h, "/api/checklist/done", Some(&sign_in(OWNER_ID))).await.0, 404, "ticks are POST only");
}

#[tokio::test]
async fn the_list_needs_a_valid_telegram_sign_in() {
    let h = harness().await;
    let now = Utc::now().timestamp();
    let other_bot = {
        let user = format!(r#"{{"id":{OWNER_ID}}}"#);
        auth::sign_for_tests("999:OTHER", &[("auth_date", &now.to_string()), ("user", &user)])
    };
    let member = sign_in(MEMBER_ID);
    let tampered = member.replace(&format!("%3A{MEMBER_ID}%2C"), &format!("%3A{OWNER_ID}%2C"));
    assert_ne!(tampered, member);
    let expired = sign_in_at(OWNER_ID, now - 24 * 3600 - 60);
    for (what, init_data) in [
        ("no sign-in", None),
        ("another bot's signature", Some(other_bot.as_str())),
        ("a changed user id", Some(tampered.as_str())),
        ("an expired sign-in", Some(expired.as_str())),
    ] {
        let (status, body) = get(&h, "/api/checklist", init_data).await;
        assert_eq!(status, 401, "{what}");
        assert!(!body.contains("water bill"), "{what}: no content with a refusal");
        let (status, _) = post(&h, "/api/checklist/done", init_data, json!({"ids": ["x"]})).await;
        assert_eq!(status, 401, "{what}");
        let (status, _) = post(&h, "/api/result", init_data, json!({"page": "p", "text": "t"})).await;
        assert_eq!(status, 401, "{what}");
    }
    assert!(h.delivered().is_empty());
    assert!(h.rows().is_empty());
}

#[tokio::test]
async fn a_shorter_sign_in_age_is_honoured() {
    let h = harness_with(|s| s.max_age_hours = 1).await;
    let now = Utc::now().timestamp();
    assert_eq!(get(&h, "/api/checklist", Some(&sign_in_at(OWNER_ID, now - 1800))).await.0, 200);
    assert_eq!(get(&h, "/api/checklist", Some(&sign_in_at(OWNER_ID, now - 3700))).await.0, 401);
}

#[tokio::test]
async fn someone_outside_the_roles_gets_nothing() {
    let h = harness().await;
    let stranger = sign_in(STRANGER_ID);
    let (status, body) = get(&h, "/api/checklist", Some(&stranger)).await;
    assert_eq!(status, 403);
    assert!(!body.contains("water bill"));
    assert_eq!(post(&h, "/api/checklist/done", Some(&stranger), json!({"ids": ["x"]})).await.0, 403);
    assert_eq!(post(&h, "/api/result", Some(&stranger), json!({"page": "p", "text": "t"})).await.0, 403);
    assert!(h.delivered().is_empty());
}

#[tokio::test]
async fn a_role_the_main_agent_does_not_serve_gets_nothing() {
    let h = harness().await;
    let bill = h.id_of("pay the water bill").await;
    for (what, id) in [("not among the agent's roles", VISITOR_ID), ("on its do-not-share list", BARRED_ID)] {
        let who = sign_in(id);
        let (status, body) = get(&h, "/api/checklist", Some(&who)).await;
        assert_eq!(status, 403, "{what}");
        assert!(!body.contains("water bill"), "{what}");
        assert_eq!(post(&h, "/api/checklist/done", Some(&who), json!({"ids": [bill]})).await.0, 403, "{what}");
        assert_eq!(post(&h, "/api/result", Some(&who), json!({"page": "p", "text": "t"})).await.0, 403, "{what}");
    }
    assert!(h.delivered().is_empty());
    assert!(h.rows().is_empty());
}

#[tokio::test]
async fn the_owner_sees_the_configured_sections_in_file_order() {
    let h = harness().await;
    let (status, body) = get(&h, "/api/checklist", Some(&sign_in(OWNER_ID))).await;
    assert_eq!(status, 200, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    let shape: Vec<(String, Vec<String>)> = body["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            let items = s["items"].as_array().unwrap().iter().map(|i| i["text"].as_str().unwrap().to_string()).collect();
            (s["title"].as_str().unwrap().to_string(), items)
        })
        .collect();
    assert_eq!(
        shape,
        vec![
            ("Due".to_string(), vec!["pay the water bill".to_string(), "renew the library card".to_string()]),
            ("Decide".to_string(), vec!["pick a paint colour".to_string()]),
        ]
    );
    assert!(body["sections"][0]["items"][0]["sent"] == false);
    assert_eq!(body["max_ticks"], MAX_TICKS);
}

#[tokio::test]
async fn a_member_without_full_access_gets_no_items_and_cannot_send() {
    let h = harness().await;
    let member = sign_in(MEMBER_ID);
    let (status, body) = get(&h, "/api/checklist", Some(&member)).await;
    assert_eq!(status, 200);
    assert!(!body.contains("water bill"));
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["sections"], json!([]));
    let id = h.id_of("pay the water bill").await;
    assert_eq!(post(&h, "/api/checklist/done", Some(&member), json!({"ids": [id]})).await.0, 403);
    assert_eq!(post(&h, "/api/result", Some(&member), json!({"page": "p", "text": "t"})).await.0, 403);
    assert!(h.delivered().is_empty());
    assert!(h.rows().is_empty());
}

#[tokio::test]
async fn an_unset_list_file_says_so() {
    let h = harness_with(|s| s.checklist_file = None).await;
    let (status, body) = get(&h, "/api/checklist", Some(&sign_in(OWNER_ID))).await;
    assert_eq!(status, 200);
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["sections"], json!([]));
    assert!(body["message"].as_str().unwrap().contains("checklist_file"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_cannot_lead_the_list_out_of_the_repository() {
    let h = harness_with(|s| s.checklist_file = Some("memory/outside.md".into())).await;
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::write(elsewhere.path().join("secret.md"), "## Due\n- a line from another folder\n").unwrap();
    std::os::unix::fs::symlink(elsewhere.path().join("secret.md"), h.repo.path().join("memory/outside.md")).unwrap();
    let (status, body) = get(&h, "/api/checklist", Some(&sign_in(OWNER_ID))).await;
    assert_eq!(status, 500, "{body}");
    assert!(!body.contains("another folder"));
}

// ── sending results back ────────────────────────────────────────────────

#[tokio::test]
async fn ticks_reach_the_agent_as_one_message_and_only_once() {
    let h = harness().await;
    let owner = sign_in(OWNER_ID);
    let bill = h.id_of("pay the water bill").await;
    let colour = h.id_of("pick a paint colour").await;

    let (status, body) = post(&h, "/api/checklist/done", Some(&owner), json!({"ids": [bill, colour, bill]})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["sent"], json!([bill, colour]));
    let delivered = h.delivered();
    assert_eq!(delivered.len(), 1, "several ticks are one message, one turn");
    assert_eq!(delivered[0].0, "owner");
    let text = &delivered[0].1;
    assert!(text.starts_with("【小網頁回報】清單打勾 2 件"), "{text}");
    assert!(text.contains("1. 〔Due・第 1 項〕pay the water bill") && text.contains("2. 〔Decide・第 1 項〕pick a paint colour"), "{text}");
    assert!(!text.contains("library card"));

    let rows = h.rows();
    assert_eq!(rows.iter().map(|r| r.state).collect::<Vec<_>>(), vec![results::State::Received, results::State::Delivered]);
    assert_eq!(rows[0].rid, rows[1].rid);
    assert_eq!((rows[1].user_id, rows[1].role.as_str(), rows[1].page.as_str()), (OWNER_ID, "owner", "checklist"));
    assert_eq!(rows[1].items, vec![bill.clone(), colour.clone()]);
    assert!(h.recorder.received_row_first.load(Ordering::SeqCst), "the result must be on disk before it is handed over");

    // The file has not changed yet; the page is told what is already on its way.
    let (_, list) = get(&h, "/api/checklist", Some(&owner)).await;
    let list: Value = serde_json::from_str(&list).unwrap();
    assert_eq!(list["sections"][0]["items"][0]["sent"], true);
    assert_eq!(list["sections"][0]["items"][1]["sent"], false);

    // The same tick again is not a second message.
    let card = h.id_of("renew the library card").await;
    let (status, body) = post(&h, "/api/checklist/done", Some(&owner), json!({"ids": [bill]})).await;
    assert_eq!((status, &body["sent"], &body["already"]), (200, &json!([]), &json!([bill])));
    assert_eq!(h.delivered().len(), 1);
    let (_, body) = post(&h, "/api/checklist/done", Some(&owner), json!({"ids": [bill, card]})).await;
    assert_eq!((&body["sent"], &body["already"]), (&json!([card]), &json!([bill])));
    assert_eq!(h.delivered().len(), 2);
    assert!(h.delivered()[1].1.contains("清單打勾 1 件") && h.delivered()[1].1.contains("library card"));
}

#[tokio::test]
async fn the_same_tick_sent_twice_at_once_is_delivered_once() {
    let h = harness().await;
    let owner = sign_in(OWNER_ID);
    let bill = h.id_of("pay the water bill").await;
    h.recorder.slow_ms.store(300, Ordering::SeqCst);
    let (first, second) = tokio::join!(
        post(&h, "/api/checklist/done", Some(&owner), json!({"ids": [bill]})),
        post(&h, "/api/checklist/done", Some(&owner), json!({"ids": [bill]})),
    );
    assert_eq!((first.0, second.0), (200, 200), "{first:?} {second:?}");
    let mut outcomes = vec![(first.1["sent"].clone(), first.1["already"].clone()), (second.1["sent"].clone(), second.1["already"].clone())];
    outcomes.sort_by_key(|(sent, _)| sent.as_array().map(Vec::len));
    assert_eq!(outcomes, vec![(json!([]), json!([bill])), (json!([bill]), json!([]))]);
    assert_eq!(h.delivered().len(), 1);
}

#[tokio::test]
async fn long_titles_and_items_still_fit_one_message() {
    let h = harness_with(|s| s.checklist_sections = Vec::new()).await;
    let owner = sign_in(OWNER_ID);
    let title = "T".repeat(200);
    let list: String =
        std::iter::once(format!("## {title}\n")).chain((0..MAX_TICKS).map(|n| format!("- {n} {}\n", "字".repeat(600)))).collect();
    std::fs::write(h.repo.path().join("memory/open-items.md"), list).unwrap();
    let (_, body) = get(&h, "/api/checklist", Some(&owner)).await;
    let body: Value = serde_json::from_str(&body).unwrap();
    let ids: Vec<Value> = body["sections"][0]["items"].as_array().unwrap().iter().map(|i| i["id"].clone()).collect();
    assert_eq!(ids.len(), MAX_TICKS);
    let (status, body) = post(&h, "/api/checklist/done", Some(&owner), json!({"ids": ids})).await;
    assert_eq!(status, 200, "{body}");
    let text = &h.delivered()[0].1;
    assert!(text.encode_utf16().count() <= 4096, "one Telegram message holds 4096: {}", text.encode_utf16().count());
    assert!(text.contains(&format!("{}. 〔", MAX_TICKS)));
}

#[tokio::test]
async fn a_tick_for_a_line_that_changed_is_not_sent() {
    let h = harness().await;
    let owner = sign_in(OWNER_ID);
    let bill = h.id_of("pay the water bill").await;
    std::fs::write(h.repo.path().join("memory/open-items.md"), LIST.replace("pay the water bill", "pay the gas bill")).unwrap();
    let (status, body) = post(&h, "/api/checklist/done", Some(&owner), json!({"ids": [bill, "0000000000000000"]})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!((&body["sent"], &body["gone"]), (&json!([]), &json!([bill, "0000000000000000"])));
    assert!(h.delivered().is_empty());
    assert!(h.rows().is_empty());
    // A section that is not shown cannot be ticked either.
    std::fs::write(h.repo.path().join("memory/open-items.md"), LIST).unwrap();
    let hidden = checklist::parse(LIST, &[]).iter().find(|s| s.title == "Later").unwrap().items[0].id.clone();
    let (_, body) = post(&h, "/api/checklist/done", Some(&owner), json!({"ids": [hidden]})).await;
    assert_eq!(body["gone"], json!([hidden]));
    assert!(h.delivered().is_empty());
}

#[tokio::test]
async fn a_handoff_that_fails_is_recorded_reported_and_can_be_retried() {
    let h = harness().await;
    let owner = sign_in(OWNER_ID);
    let bill = h.id_of("pay the water bill").await;
    h.recorder.fail.store(true, Ordering::SeqCst);
    let (status, body) = post(&h, "/api/checklist/done", Some(&owner), json!({"ids": [bill]})).await;
    assert_eq!(status, 502, "{body}");
    assert_eq!((&body["ok"], &body["reason"]), (&json!(false), &json!("not_delivered")));
    let rows = h.rows();
    assert_eq!(rows.iter().map(|r| r.state).collect::<Vec<_>>(), vec![results::State::Received, results::State::Failed]);
    assert!(rows[1].error.as_deref().unwrap().contains("topic unreachable"));

    h.recorder.fail.store(false, Ordering::SeqCst);
    let (status, body) = post(&h, "/api/checklist/done", Some(&owner), json!({"ids": [bill]})).await;
    assert_eq!((status, &body["sent"]), (200, &json!([bill])), "a failed send does not count as sent");
    assert_eq!(h.delivered().len(), 1);
}

#[tokio::test]
async fn a_result_that_cannot_be_recorded_is_not_handed_over() {
    let h = harness().await;
    // The results file can be read but not added to.
    let file = results::path(h.data.path());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "").unwrap();
    let mut locked = std::fs::metadata(&file).unwrap().permissions();
    locked.set_readonly(true);
    std::fs::set_permissions(&file, locked).unwrap();
    let (status, body) = post(&h, "/api/result", Some(&sign_in(OWNER_ID)), json!({"page": "demo", "text": "picked B"})).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["reason"], "not_recorded");
    assert!(h.delivered().is_empty());
}

#[tokio::test]
async fn nothing_is_handed_over_when_the_results_cannot_be_read() {
    let h = harness().await;
    // A file where the results folder should be.
    std::fs::write(h.data.path().join("miniapp"), "in the way").unwrap();
    let (status, body) = post(&h, "/api/result", Some(&sign_in(OWNER_ID)), json!({"page": "demo", "text": "picked B"})).await;
    assert_eq!((status, &body["reason"]), (500, &json!("unreadable")), "{body}");
    assert!(h.delivered().is_empty());
}

#[tokio::test]
async fn any_page_can_report_text() {
    let h = harness().await;
    let owner = sign_in(OWNER_ID);
    let (status, body) = post(&h, "/api/result", Some(&owner), json!({"page": "seat-map", "text": "  picked row B  "})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(h.delivered(), vec![("owner".to_string(), "【小網頁回報｜seat-map】\npicked row B".to_string())]);
    let rows = h.rows();
    assert_eq!((rows[1].state, rows[1].page.as_str()), (results::State::Delivered, "seat-map"));
    assert!(rows[1].items.is_empty());

    let long = "字".repeat(MAX_RESULT_CHARS + 1);
    for bad in [
        json!({"text": "no page"}),
        json!({"page": "Bad Name", "text": "t"}),
        json!({"page": "p", "text": "   "}),
        json!({"page": "p", "text": long}),
        json!({"page": "p".repeat(41), "text": "t"}),
        json!("not an object"),
    ] {
        assert_eq!(post(&h, "/api/result", Some(&owner), bad.clone()).await.0, 400, "{bad}");
    }
    for bad in [json!({}), json!({"ids": []}), json!({"ids": "x"}), json!({"ids": [1]}), json!({"ids": vec!["x"; MAX_TICKS + 1]})] {
        assert_eq!(post(&h, "/api/checklist/done", Some(&owner), bad.clone()).await.0, 400, "{bad}");
    }
    assert_eq!(h.delivered().len(), 1, "refused requests deliver nothing");
}

#[tokio::test]
async fn posts_must_be_json_and_small() {
    let h = harness().await;
    let owner = sign_in(OWNER_ID);
    let body = json!({"page": "p", "text": "t"}).to_string();
    for kind in ["text/plain", "application/x-www-form-urlencoded"] {
        assert_eq!(post_raw(&h, "/api/result", Some(&owner), kind, body.clone()).await.0, 415, "{kind}");
    }
    assert_eq!(post_raw(&h, "/api/result", Some(&owner), "application/json; charset=utf-8", body).await.0, 200);
    let huge = json!({"page": "p", "text": "x".repeat(MAX_BODY_BYTES)}).to_string();
    assert_eq!(post_raw(&h, "/api/result", Some(&owner), "application/json", huge).await.0, 413);
    assert_eq!(post_raw(&h, "/api/result", Some(&owner), "application/json", "{not json".into()).await.0, 400);
    assert_eq!(h.delivered().len(), 1);
}

#[tokio::test]
async fn a_burst_of_results_is_slowed_down() {
    let h = harness().await;
    let owner = sign_in(OWNER_ID);
    for n in 0..RESULTS_PER_WINDOW {
        let (status, _) = post(&h, "/api/result", Some(&owner), json!({"page": "p", "text": format!("result {n}")})).await;
        assert_eq!(status, 200, "result {n}");
    }
    let (status, body) = post(&h, "/api/result", Some(&owner), json!({"page": "p", "text": "one too many"})).await;
    assert_eq!((status, &body["reason"]), (429, &json!("slow_down")));
    let bill = h.id_of("pay the water bill").await;
    assert_eq!(post(&h, "/api/checklist/done", Some(&owner), json!({"ids": [bill]})).await.0, 429);
    assert_eq!(h.delivered().len(), RESULTS_PER_WINDOW);
}

#[tokio::test]
async fn the_agent_is_told_which_of_two_identical_lines_was_ticked() {
    let h = harness().await;
    std::fs::write(h.repo.path().join("memory/open-items.md"), "## Due\n- call the bank\n- call the bank\n").unwrap();
    let (_, list) = get(&h, "/api/checklist", Some(&sign_in(OWNER_ID))).await;
    let list: Value = serde_json::from_str(&list).unwrap();
    let second = list["sections"][0]["items"][1]["id"].as_str().unwrap().to_string();
    let (status, body) = post(&h, "/api/checklist/done", Some(&sign_in(OWNER_ID)), json!({"ids": [second]})).await;
    assert_eq!(status, 200, "{body}");
    let text = &h.delivered()[0].1;
    assert!(text.contains("1. 〔Due・第 2 項〕call the bank"), "{text}");
}

#[tokio::test]
async fn the_agent_is_told_which_of_two_sections_with_one_name_was_meant() {
    let h = harness().await;
    let list = "## Due\n- call the bank\n\n## Later\n- nap\n\n## Due\n- call the bank\n";
    std::fs::write(h.repo.path().join("memory/open-items.md"), list).unwrap();
    let (_, shown) = get(&h, "/api/checklist", Some(&sign_in(OWNER_ID))).await;
    let shown: Value = serde_json::from_str(&shown).unwrap();
    let ids: Vec<String> = shown["sections"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["items"].as_array().unwrap().iter())
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids.len(), 2, "{shown}");
    let (status, body) = post(&h, "/api/checklist/done", Some(&sign_in(OWNER_ID)), json!({"ids": [ids[1]]})).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = post(&h, "/api/checklist/done", Some(&sign_in(OWNER_ID)), json!({"ids": [ids[0]]})).await;
    assert_eq!(status, 200, "{body}");
    let delivered = h.delivered();
    assert!(delivered[0].1.contains("1. 〔Due（同名第 2 段）・第 1 項〕call the bank"), "{}", delivered[0].1);
    assert!(delivered[1].1.contains("1. 〔Due（同名第 1 段）・第 1 項〕call the bank"), "{}", delivered[1].1);
}

#[tokio::test]
async fn a_send_is_carried_through_when_the_page_goes_away() {
    let h = harness().await;
    let bill = h.id_of("pay the water bill").await;
    h.recorder.slow_ms.store(400, Ordering::SeqCst);
    let impatient = crate::http::telegram_client_builder().no_proxy().timeout(Duration::from_millis(100)).build().unwrap();
    let gone = impatient
        .post(format!("http://{}/api/checklist/done", h.addr))
        .header(INIT_DATA_HEADER, sign_in(OWNER_ID))
        .header("content-type", "application/json")
        .body(json!({"ids": [bill]}).to_string())
        .send()
        .await;
    assert!(gone.is_err(), "the page stopped waiting and closed the connection");
    drop(impatient);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(h.delivered().len(), 1, "the send went through all the same");
    use results::State::{Delivered, Received};
    assert_eq!(h.rows().iter().map(|r| r.state).collect::<Vec<_>>(), vec![Received, Delivered]);
}

#[tokio::test]
async fn the_limit_is_still_counting_after_a_restart() {
    let mut h = harness().await;
    let owner = sign_in(OWNER_ID);
    for n in 0..RESULTS_PER_WINDOW {
        let (status, _) = post(&h, "/api/result", Some(&owner), json!({"page": "p", "text": format!("result {n}")})).await;
        assert_eq!(status, 200, "result {n}");
    }
    h.restart().await;
    let (status, body) = post(&h, "/api/result", Some(&owner), json!({"page": "p", "text": "one too many"})).await;
    assert_eq!((status, &body["reason"]), (429, &json!("slow_down")));
    assert_eq!(h.delivered().len(), RESULTS_PER_WINDOW);
}

#[test]
fn the_limit_frees_up_after_the_window() {
    let data = tempfile::tempdir().unwrap();
    let service = Service::new(
        Settings::default(),
        roles(),
        data.path().to_path_buf(),
        desk(std::path::Path::new("")),
        auth::Verifier::from_bot_token(TOKEN),
        Arc::new(Recorder::default()),
    );
    let start = Utc::now();
    let window = chrono::Duration::from_std(RESULT_WINDOW).unwrap();
    for n in 0..RESULTS_PER_WINDOW {
        assert!(service.admit(OWNER_ID, start).is_ok(), "result {n}");
        let arrival = results::Row {
            rid: n.to_string(),
            at: start,
            state: results::State::Received,
            user_id: OWNER_ID,
            role: "owner".into(),
            page: "p".into(),
            items: Vec::new(),
            text: "t".into(),
            error: None,
        };
        results::append(data.path(), &arrival).unwrap();
    }
    assert!(service.admit(OWNER_ID, start + window - chrono::Duration::seconds(1)).is_err());
    assert!(service.admit(MEMBER_ID, start).is_ok(), "the limit is per member");
    assert!(service.admit(OWNER_ID, start + window).is_ok());
}

#[tokio::test]
async fn a_send_whose_outcome_could_not_be_written_is_not_repeated_even_after_a_restart() {
    let mut h = harness().await;
    let owner = sign_in(OWNER_ID);
    let bill = h.id_of("pay the water bill").await;
    h.recorder.lose_the_file.store(true, Ordering::SeqCst);
    let (status, body) = post(&h, "/api/checklist/done", Some(&owner), json!({"ids": [bill]})).await;
    assert_eq!((status, &body["sent"]), (200, &json!([bill])), "it did reach the agent: {body}");
    h.find_the_file();
    let states: Vec<_> = h.rows().iter().map(|r| r.state).collect();
    assert_eq!(states, vec![results::State::Received], "the outcome was not written");

    for restarted in [false, true] {
        if restarted {
            h.restart().await;
        }
        let (status, body) = post(&h, "/api/checklist/done", Some(&owner), json!({"ids": [bill]})).await;
        assert_eq!((status, &body["sent"], &body["already"]), (200, &json!([]), &json!([bill])), "{restarted}: {body}");
        assert_eq!(h.delivered().len(), 1);
    }
}

#[tokio::test]
async fn a_failed_send_whose_outcome_could_not_be_written_can_be_sent_again() {
    let h = harness().await;
    let owner = sign_in(OWNER_ID);
    let bill = h.id_of("pay the water bill").await;
    h.recorder.fail.store(true, Ordering::SeqCst);
    h.recorder.lose_the_file.store(true, Ordering::SeqCst);
    let (status, body) = post(&h, "/api/checklist/done", Some(&owner), json!({"ids": [bill]})).await;
    assert_eq!((status, &body["reason"]), (502, &json!("not_delivered")), "{body}");
    h.find_the_file();
    h.recorder.fail.store(false, Ordering::SeqCst);

    let (status, body) = post(&h, "/api/checklist/done", Some(&owner), json!({"ids": [bill]})).await;
    assert_eq!((status, &body["sent"]), (200, &json!([bill])), "{body}");
    assert_eq!(h.delivered().len(), 1);
    // The second send took the missing outcome of the first to the file.
    use results::State::{Delivered, Failed, Received};
    let states: Vec<_> = h.rows().iter().map(|r| r.state).collect();
    assert_eq!(states, vec![Received, Failed, Received, Delivered]);
}

// ── the listener ────────────────────────────────────────────────────────

#[test]
fn only_loopback_peers_are_served() {
    assert!(peer_allowed("127.0.0.1:5000".parse().unwrap()));
    assert!(peer_allowed("[::1]:5000".parse().unwrap()));
    for outside in ["192.168.1.20:5000", "100.64.0.7:5000", "8.8.8.8:5000", "[fd7a:115c:a1e0::1]:5000"] {
        assert!(!peer_allowed(outside.parse().unwrap()), "{outside}");
    }
}

#[tokio::test]
async fn the_service_binds_loopback_only() {
    let h = harness().await;
    assert!(h.addr.ip().is_loopback());
    assert_eq!(h.addr.ip(), std::net::IpAddr::V4(Ipv4Addr::LOCALHOST));
}

#[test]
fn the_listener_checks_the_peer_and_never_binds_a_wider_address() {
    let src = code_of(include_str!("mod.rs"));
    assert!(src.contains(&["TcpListener::bind((Ipv4Addr::", "LOCALHOST, service.settings.port))"].concat()));
    assert!(!src.contains(&["Ipv4Addr::", "UNSPECIFIED"].concat()) && !src.contains(&["0.0", ".0.0"].concat()));
    let serve = &src[src.find(&["async fn ", "serve("].concat()).unwrap()..];
    assert!(serve.contains(&["if !peer_", "allowed(peer)"].concat()), "every accepted connection is checked");
    // Nothing here starts a tunnel or runs a program.
    for forbidden in [["tail", "scale"].concat(), ["Command", "::new"].concat(), ["fun", "nel"].concat()] {
        assert!(!src.to_lowercase().contains(&forbidden.to_lowercase()), "{forbidden}");
    }
}

// ── settings ────────────────────────────────────────────────────────────

#[test]
fn absent_settings_mean_off_and_unknown_fields_are_refused() {
    let none: Settings = serde_yaml::from_str("{}").unwrap();
    assert_eq!(none, Settings::default());
    assert!(!none.enabled);
    assert_eq!((none.port, none.max_age_hours), (8787, 24));
    assert!(none.problems(None).is_empty());
    assert!(serde_yaml::from_str::<Settings>("enabled: true\npublic: true\n").is_err());
    let set: Settings =
        serde_yaml::from_str("enabled: true\nchecklist_file: memory/list.md\nchecklist_sections: [Due]\n").unwrap();
    assert_eq!(set.checklist_file.as_deref(), Some(std::path::Path::new("memory/list.md")));
    assert!(set.problems(None).is_empty());
}

#[test]
fn bad_settings_are_named() {
    let fields = |s: &Settings, other: Option<u16>| s.problems(other).into_iter().map(|(f, _)| f).collect::<Vec<_>>();
    let on = Settings { enabled: true, ..Default::default() };
    assert_eq!(fields(&Settings { port: 0, ..on.clone() }, None), vec!["port"]);
    assert_eq!(fields(&on, Some(8787)), vec!["port"], "two services cannot share a port");
    assert!(fields(&on, Some(8790)).is_empty());
    assert!(fields(&Settings::default(), Some(8787)).is_empty(), "off = nothing to clash with");
    for hours in [0, 169] {
        assert_eq!(fields(&Settings { max_age_hours: hours, ..on.clone() }, None), vec!["max_age_hours"]);
    }
    for file in ["/etc/passwd", "../other/list.md", "memory/../../list.md", ""] {
        let s = Settings { checklist_file: Some(file.into()), ..on.clone() };
        assert_eq!(fields(&s, None), vec!["checklist_file"], "{file}");
    }
    let s = Settings { checklist_sections: vec!["Due".into(), " ".into()], ..on };
    assert_eq!(fields(&s, None), vec!["checklist_sections"]);
}

#[test]
fn a_user_id_maps_to_exactly_one_role() {
    let mut roles = roles();
    assert_eq!(
        member_for(&roles, OWNER_ID, Some("op".into())),
        Some(Member { user_id: OWNER_ID, username: Some("op".into()), role: "owner".into(), full_access: true })
    );
    assert_eq!(member_for(&roles, MEMBER_ID, None).map(|m| m.full_access), Some(false));
    assert_eq!(member_for(&roles, STRANGER_ID, None), None);
    assert_eq!(member_for(&roles, -42, None), None, "a group id is not a person");
    // A private-chat role: the chat is the user.
    roles.insert("solo".into(), RoleSpec { chat_id: 80, full_access: true, ..Default::default() });
    assert_eq!(member_for(&roles, 80, None).map(|m| m.role), Some("solo".to_string()));
    // The same person under two roles: neither.
    roles.insert("twin".into(), RoleSpec { chat_id: -43, user_id: Some(OWNER_ID), ..Default::default() });
    assert_eq!(member_for(&roles, OWNER_ID, None), None);
}

// ── wiring ──────────────────────────────────────────────────────────────

/// Source with the test module cut off and comment lines removed, so a
/// needle cannot be satisfied by a comment or by the test that looks for it.
fn code_of(source: &str) -> String {
    source
        .split(&["#[cfg(", "test)]"].concat())
        .next()
        .unwrap()
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn boot_starts_the_service_only_when_enabled_and_after_services_are_ready() {
    let src = code_of(include_str!("../main.rs"));
    let call = ["miniapp::", "start(&cfg.miniapp, &token, bot.clone(), services.clone())"].concat();
    let at = src.find(&call).expect("main.rs must start the mini app service");
    let guard = ["if cfg.miniapp", ".enabled {"].concat();
    let guard_at = src[..at].rfind(&guard).expect("the service starts only when enabled");
    assert!(at - guard_at < 200, "the enabled check must be the one around the start call");
    assert!(src[..at].contains(&["svc.cron_store", " = Some("].concat()));
    assert!(src[at..].contains(&["run_teloxide", "(bot, services,"].concat()));
}

#[test]
fn start_delivers_through_the_ordinary_message_path() {
    let src = code_of(include_str!("mod.rs"));
    let start = &src[src.find(&["pub async fn ", "start("].concat()).unwrap()..];
    let start = &start[..start.find("\n}\n").unwrap()];
    assert!(start.contains(&["TopicDelivery::", "new(bot, services.clone())"].concat()));
    assert!(start.contains(&["Arc::new(", "delivery)"].concat()), "the real delivery, not a stand-in");
    assert!(start.contains(&["Verifier::from_bot_token(", "bot_token)"].concat()));
    let deliver = &src[src.find(&["impl Deliver for ", "TopicDelivery"].concat()).unwrap()..];
    let deliver = &deliver[..deliver.find("\n}\n").unwrap()];
    assert!(deliver.contains(&["teloxide_runner::handle_message_", "update(self.bot.clone(), self.services.clone(), msg)"].concat()));
    assert!(deliver.contains(&["self.identity(", "&member.role)?"].concat()));
    assert!(deliver.contains(&["if uid != ", "member.user_id"].concat()), "never under another member's id");
    // What the ordinary path would set aside is refused before it is posted.
    let post = deliver.find(&[".send_", "plain("].concat()).unwrap();
    let signing_in = deliver.find(&["self.services.model_auth.", "has_active_for(uid, chat.0).await"].concat());
    assert!(signing_in.is_some_and(|at| at < post), "a member mid sign-in is told it was not sent");
    assert!(deliver[signing_in.unwrap()..post].contains("bail!"));
    // Results are recorded before the handoff, and both go through hand_over.
    let hand_over = &src[src.find(&["async fn ", "hand_over("].concat()).unwrap()..];
    let record = hand_over.find(&["results::", "append("].concat()).unwrap();
    let handoff = hand_over.find(&["self.delivery.", "deliver("].concat()).unwrap();
    assert!(record < handoff);
    assert_eq!(src.matches(&["self.delivery.", "deliver("].concat()).count(), 1, "one door to the agent");
    assert_eq!(src.matches(&["self.hand_", "over(member"].concat()).count(), 2, "ticks and free results both use it");
    // Each of the two counts the member's results under the lock it sends under.
    let lock = ["let _sending = self.sending.", "lock().await;"].concat();
    let admit = ["self.admit(member.user_id, ", "Utc::now())"].concat();
    assert_eq!((src.matches(&lock).count(), src.matches(&admit).count()), (2, 2));
    for (held, counted) in src.match_indices(&lock).zip(src.match_indices(&admit)) {
        assert!(held.0 < counted.0);
    }
}

#[test]
fn every_data_route_identifies_the_caller_first() {
    let src = code_of(include_str!("mod.rs"));
    let route = &src[src.find(&["async fn ", "route("].concat()).unwrap()..];
    let route = &route[..route.find("\n}\n").unwrap()];
    assert_eq!(route.matches(&["service.identify(", "req.headers())"].concat()).count(), 2);
    let identify = &src[src.find(&["fn ", "identify("].concat()).unwrap()..];
    let identify = &identify[..identify.find("\n    }\n").unwrap()];
    assert!(
        identify.contains(&["check_role(&self.main_agent, ", "&member.role) != BoundaryVerdict::Allowed"].concat()),
        "the main agent's boundary decides who is served"
    );
    let post = &route[route.find(&["\"/api/checklist/", "done\""].concat()).unwrap()..];
    let identify = post.find(&["service.", "identify("].concat()).unwrap();
    let read = post.find(&["read_", "json(req)"].concat()).unwrap();
    assert!(identify < read, "a caller who is not signed in never has a body read");
}

// ── end to end: a tick becomes a turn for the main agent ────────────────

struct CapturingAgent {
    seen: tokio::sync::mpsc::UnboundedSender<(String, String, String)>,
}

#[async_trait::async_trait]
impl crate::bot::AgentDispatcher for CapturingAgent {
    async fn dispatch(
        &self,
        agent: &crate::agents::LoadedAgent,
        source_role: &str,
        text: &str,
    ) -> Result<crate::bot::AgentResponse, crate::bot::DispatchError> {
        let _ = self.seen.send((agent.handle.name.clone(), source_role.to_string(), text.to_string()));
        Ok(crate::bot::AgentResponse { text: "noted".into(), actual_model: None })
    }
}

/// A local stand-in for Telegram: records `sendMessage`, answers everything.
async fn fake_telegram() -> (String, Arc<StdMutex<Vec<Value>>>) {
    let sent: Arc<StdMutex<Vec<Value>>> = Arc::default();
    let sink = sent.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let next = Arc::new(std::sync::atomic::AtomicI32::new(100));
        while let Ok((socket, _)) = listener.accept().await {
            let (sink, next) = (sink.clone(), next.clone());
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |req: Request<Body>| {
                    let (sink, next) = (sink.clone(), next.clone());
                    async move {
                        let method = req.uri().path().to_lowercase();
                        let bytes = hyper::body::to_bytes(req.into_body()).await.unwrap();
                        if method.ends_with("sendmessage") {
                            if let Ok(body) = serde_json::from_slice::<Value>(&bytes) {
                                sink.lock().unwrap().push(body);
                            }
                        }
                        // Methods that return a message; the rest answer `true`.
                        let result = if method.ends_with("sendmessage") || method.ends_with("editmessagetext") {
                            json!({"message_id": next.fetch_add(1, Ordering::SeqCst),
                                "date": Utc::now().timestamp(), "message_thread_id": 7,
                                "chat": {"id": -42, "type": "supergroup", "title": "room", "is_forum": true},
                                "text": "sent"})
                        } else {
                            json!(true)
                        };
                        Ok::<_, Infallible>(Response::new(Body::from(json!({"ok": true, "result": result}).to_string())))
                    }
                });
                let _ = hyper::server::conn::Http::new().serve_connection(socket, service).await;
            });
        }
    });
    (url, sent)
}

/// What the room saw after `sends` (each a list of item texts ticked and
/// sent together) went through the real service, message path and queue.
struct Room {
    /// (agent, role, text) of every turn the dispatcher was given.
    turns: Vec<(String, String, String)>,
    /// `sendMessage` bodies Telegram received.
    posted: Vec<Value>,
    rows: Vec<results::Row>,
    sender_recorded_as: Option<String>,
}

/// `quiet_seconds` is `debounce_seconds`: how long the ordinary path waits
/// for a member's next message before it answers (0 = it does not wait).
async fn room(quiet_seconds: u64, sends: &[&[&str]]) -> Room {
    use crate::bot::teloxide_runner::handler_container_tests::smoke_services;
    let (url, sent) = fake_telegram().await;
    let bot = Tg::new(teloxide::Bot::new(TOKEN).set_api_url(url.parse().unwrap()));
    let (mut services, _data) = smoke_services(&bot);
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join("memory")).unwrap();
    std::fs::write(repo.path().join("memory/open-items.md"), LIST).unwrap();
    let (seen_tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
    {
        let s = Arc::get_mut(&mut services).unwrap();
        s.routing_config.supervisor_agent = Some("desk".into());
        s.routing_config.fallback_agent = "desk".into();
        s.routing_config.debounce_seconds = quiet_seconds;
        s.dispatcher = Arc::new(CapturingAgent { seen: seen_tx });
        s.voice.stt = crate::config::schema::SttMode::Off;
        s.roles.insert(
            "operator".into(),
            RoleSpec { chat_id: -42, user_id: Some(OWNER_ID), full_access: true, ..Default::default() },
        );
        s.agents.push(crate::agents::LoadedAgent {
            handle: crate::agents::AgentHandle { name: "desk".into(), repo_path: repo.path().to_path_buf() },
            boundary: crate::config::BoundarySpec {
                allowed_roles: vec!["operator".into()],
                cannot_share_with: vec![],
                allowed_skills: None,
            },
            persistent_session: false,
            routing: Default::default(),
            thread_id: 7,
        });
    }
    let settings = Settings {
        enabled: true,
        port: 0,
        checklist_file: Some("memory/open-items.md".into()),
        ..Default::default()
    };
    let addr = start(&settings, TOKEN, bot, services.clone()).await.unwrap();
    assert!(addr.ip().is_loopback());

    let owner = sign_in(OWNER_ID);
    let list = client().get(format!("http://{addr}/api/checklist")).header(INIT_DATA_HEADER, &owner).send().await.unwrap();
    let list: Value = serde_json::from_str(&list.text().await.unwrap()).unwrap();
    let id_of = |text: &str| {
        let sections = list["sections"].as_array().unwrap();
        let mut items = sections.iter().flat_map(|s| s["items"].as_array().unwrap().iter());
        items.find(|i| i["text"] == text).unwrap_or_else(|| panic!("{text} is not on the list"))["id"].clone()
    };
    for texts in sends {
        let ids: Vec<Value> = texts.iter().map(|text| id_of(text)).collect();
        let response = client()
            .post(format!("http://{addr}/api/checklist/done"))
            .header(INIT_DATA_HEADER, &owner)
            .header("content-type", "application/json")
            .body(json!({"ids": ids}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200, "{}", response.text().await.unwrap());
    }

    let first = tokio::time::timeout(Duration::from_secs(20), seen.recv()).await.expect("the main agent gets a turn");
    let mut turns = vec![first.unwrap()];
    // Any further turn would start within the quiet window; wait it out.
    while let Ok(Some(turn)) = tokio::time::timeout(Duration::from_secs(quiet_seconds + 2), seen.recv()).await {
        turns.push(turn);
    }
    let rows = std::fs::read_to_string(results::path(&services.data_dir))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    Room {
        turns,
        posted: sent.lock().unwrap().clone(),
        rows,
        sender_recorded_as: services.seen_usernames.role_of(&format!("user_{OWNER_ID}")),
    }
}

#[tokio::test]
async fn a_tick_becomes_a_message_in_the_main_topic_and_a_turn_for_its_agent() {
    let room = room(0, &[&["pay the water bill"]]).await;
    assert_eq!(room.turns.len(), 1, "{:?}", room.turns);
    let (agent, role, text) = &room.turns[0];
    assert_eq!((agent.as_str(), role.as_str()), ("desk", "operator"));
    assert!(text.contains("【小網頁回報】清單打勾 1 件") && text.contains("pay the water bill"), "{text}");
    let receipt = room
        .posted
        .iter()
        .find(|m| m["text"].as_str().is_some_and(|t| t.starts_with("【小網頁回報】")))
        .expect("posted in the room");
    assert_eq!((&receipt["chat_id"], &receipt["message_thread_id"]), (&json!(-42), &json!(7)));
    assert_eq!(room.rows.last().unwrap().state, results::State::Delivered);
    // The sender is recorded under the username Telegram signed.
    assert_eq!(room.sender_recorded_as.as_deref(), Some("operator"));
}

/// With the quiet window on (the shipped default is on), two sends close
/// together are answered like two messages typed close together: both are
/// posted, and the agent gets one turn that carries both.
#[tokio::test]
async fn two_sends_inside_the_quiet_window_reach_the_agent_together() {
    let room = room(1, &[&["pay the water bill"], &["renew the library card"]]).await;
    let receipts = room.posted.iter().filter(|m| m["text"].as_str().is_some_and(|t| t.starts_with("【小網頁回報】"))).count();
    assert_eq!(receipts, 2, "each send is posted in the room");
    assert_eq!(room.turns.len(), 1, "one turn for the pair: {:?}", room.turns);
    let (agent, role, text) = &room.turns[0];
    assert_eq!((agent.as_str(), role.as_str()), ("desk", "operator"));
    assert!(text.contains("pay the water bill") && text.contains("renew the library card"), "nothing is lost: {text}");
    use results::State::{Delivered, Received};
    assert_eq!(room.rows.iter().map(|r| r.state).collect::<Vec<_>>(), vec![Received, Delivered, Received, Delivered]);
}

#[test]
fn the_page_redraws_ticks_from_what_will_be_sent() {
    let page = include_str!("page.html");
    let render = &page[page.find("function render(sections)").unwrap()..];
    let render = &render[..render.find("function load(").unwrap()];
    assert!(render.contains(r#"if (picked.indexOf(item.id) >= 0) button.setAttribute("aria-pressed", "true");"#));
    assert!(render.contains("picked = picked.filter(function (id) { return open[id]; });"));
}

#[test]
fn the_page_asks_the_browser_to_finish_a_send_after_it_is_closed() {
    let page = include_str!("page.html");
    let call = &page[page.find("function call(method, path, body)").unwrap()..];
    let call = &call[..call.find("return fetch(").unwrap()];
    assert!(call.contains("options.keepalive = true;"));
}

#[tokio::test]
async fn nothing_is_posted_while_the_topic_is_collecting_messages() {
    use crate::bot::teloxide_runner::handler_container_tests::smoke_services;
    let (url, sent) = fake_telegram().await;
    let bot = Tg::new(teloxide::Bot::new(TOKEN).set_api_url(url.parse().unwrap()));
    let (mut services, _data) = smoke_services(&bot);
    {
        let s = Arc::get_mut(&mut services).unwrap();
        s.routing_config.supervisor_agent = Some("desk".into());
        s.roles.insert(
            "operator".into(),
            RoleSpec { chat_id: -42, user_id: Some(OWNER_ID), full_access: true, ..Default::default() },
        );
        let mut agent = desk(std::path::Path::new(""));
        agent.boundary.allowed_roles = vec!["operator".into()];
        s.agents.push(agent);
    }
    let _ = services.multimsg.start(7, -42, Some(7), OWNER_ID, Utc::now());
    let delivery = TopicDelivery::new(bot, services.clone()).unwrap();
    let member = Member { user_id: OWNER_ID, username: None, role: "operator".into(), full_access: true };
    let refused = delivery.deliver(&member, "【小網頁回報】清單打勾 1 件").await;
    assert!(refused.is_err(), "the handler would hold it in the collection, not answer it");
    assert!(sent.lock().unwrap().is_empty(), "nothing went to the room: {:?}", sent.lock().unwrap());
}
