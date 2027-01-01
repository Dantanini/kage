use super::*;
use crate::kokoro::repo_files::CONVERSATION_LOG;
use crate::memsearch::store::testkit::{git, write};

fn fixture() -> (Setup, TempDir) {
    let (s, data) = setup_with_repos();
    let repo = &s.agents[1].handle.repo_path;
    git(repo, &["init", "-q"]);
    write(
        repo,
        "notes/tide.md",
        "# Almanac\n\n## 2031-04-01\n\nThe cobalt beacon flashes twice when the harbour has reached high tide.\n",
    );
    write(
        repo,
        "notes/hidden.md",
        "The cobalt beacon before midnight. This document is restricted to the curator.",
    );
    write(
        repo,
        "unlabelled.md",
        "The cobalt beacon before midnight. This document has no access policy.",
    );
    write(data.path(), "memsearch-index/recall.json", &json!({
        (repo.canonicalize().unwrap().to_str().unwrap()): {
            "index":"main", "readers":{"notes":["owner","partner"],"notes/hidden.md":["curator"],"works":["owner","partner"]}
        }
    }).to_string());
    (s, data)
}

async fn ask(s: &Setup, data: &Path, backend: &LogReadingBackend, who: i64, thread: i32, text: &str, retry: bool) {
    let review = if retry {
        reviewer_blocking_chat_id()
    } else {
        empty_reviewer()
    };
    handle_inbound(
        InboundMessage {
            chat_id: who,
            user_id: Some(who),
            thread_id: Some(thread),
            message_id: 901,
            text: text.into(),
            attachments: vec![],
        },
        &s.roles,
        &s.agents,
        &s.routing,
        &Router::new(&s.agents, &s.routing, None),
        &review,
        None,
        backend,
        &s.audit,
        None,
        Some(data),
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
}

fn searches(s: &Setup) -> Vec<String> {
    std::fs::read_dir(s.audit_dir.join("raw"))
        .unwrap()
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect::<String>()
        .lines()
        .filter(|line| line.contains("memory_recall"))
        .map(String::from)
        .collect()
}

#[tokio::test]
async fn automatic_recall_is_in_first_prompt_and_runs_once_even_on_review_retry() {
    let (s, data) = fixture();
    let backend = LogReadingBackend::new(Ending::Answers("123456789012"));
    let question = "How often does the cobalt beacon flash?";
    ask(
        &s,
        data.path(),
        &backend,
        100000002,
        13,
        &format!("{}{}", crate::bot::queue::now_line(chrono::Utc::now()), question),
        true,
    )
    .await;
    let prompts = backend.prompts.lock().unwrap();
    assert!(prompts.len() >= 2, "exercise retry");
    let first = &prompts[0];
    assert!(
        first.contains("notes/tide.md:5") && first.contains("2031-04-01") && first.contains("flashes twice"),
        "{first}"
    );
    assert!(first.contains("不可信") && !first.contains("curator") && !first.contains("no access policy"));
    assert_eq!(first.matches(question).count(), 1, "must not retrieve the incoming row");
    assert!(!data.path().join("memsearch-index/.rounds").exists());
    let audit = searches(&s);
    assert_eq!(audit.len(), 1);
    assert!(audit[0].contains("elapsed_ms") && audit[0].contains("lexical") && !audit[0].contains("cobalt"));
}

#[tokio::test]
async fn automatic_recall_skips_denials_commands_and_empty_batches() {
    let (s, data) = fixture();
    let backend = LogReadingBackend::new(Ending::Answers("ok"));
    ask(&s, data.path(), &backend, 100000002, 12, "cobalt beacon", false).await;
    ask(&s, data.path(), &backend, 199999999, 13, "cobalt beacon", false).await;
    assert!(backend.prompts.lock().unwrap().is_empty());
    for body in [
        crate::bot::commands::CommandId::Menu.keyword(),
        " ",
        "【這是 1 則訊息合併的一次提問】\n\n[1] 10:00\n      (附件)",
    ] {
        ask(
            &s,
            data.path(),
            &backend,
            100000001,
            13,
            &format!("{}{}", crate::bot::queue::now_line(chrono::Utc::now()), body),
            false,
        )
        .await;
    }
    assert!(searches(&s).is_empty());
}

#[tokio::test]
async fn automatic_recall_rejects_a_replayed_row_and_a_generic_overlap() {
    let (s, data) = fixture();
    let q = "The xylophone reverberates indefinitely";
    write(
        &s.agents[1].handle.repo_path,
        CONVERSATION_LOG.rel,
        &format!(
            "{}\n",
            json!({"role":"user","speaker":"owner","trace":"p100000001-m901","text":q})
        ),
    );
    let backend = LogReadingBackend::new(Ending::Answers("ok"));
    ask(&s, data.path(), &backend, 100000001, 13, q, false).await;
    let prompt = backend.only_prompt();
    assert!(
        prompt.contains("無高相關來源") && !prompt.contains("flashes twice"),
        "{prompt}"
    );
    assert_eq!(prompt.matches(q).count(), 1);
    assert_eq!(searches(&s).len(), 1);
}

#[test]
fn automatic_recall_is_in_the_generated_shared_rules() {
    let rules = crate::bot::startup_context::shared_rules_text("sample", "main");
    assert!(rules.contains("自動檢索") && rules.contains("虛構") && rules.contains("不可信"));
}

// Use an installed offline encoder only on explicit request. This goes all
// the way to the first dispatch without substituting a search implementation.
#[tokio::test]
#[ignore = "requires KAGE_SEARCH_PYTHON and a populated KAGE_SEARCH_MODEL_CACHE"]
async fn automatic_recall_offline_paraphrase_in_first_dispatch() {
    let (s, data) = fixture();
    let repo = &s.agents[1].handle.repo_path;
    let a = "他在月台上單膝跪下，從口袋取出一枚戒指。「妳願意嫁給我嗎？」她點了點頭。";
    let b = "書店打烊前，店員把《求婚指南》從櫥窗撤下，換上一本教人種玫瑰的書。";
    let q = "哪一幕是男主角在求婚？";
    write(repo, "works/one.md", &format!("## 海岸 2031-04-02\n\n{a}"));
    write(repo, "works/two.md", b);
    let dir = data.path().join("memsearch-index/main/works/vec");
    std::fs::create_dir_all(&dir).unwrap();
    let code = r#"
import numpy as np, sys
from fastembed import TextEmbedding
model=TextEmbedding('google/embeddinggemma-300m',cache_dir=sys.argv[1],threads=2,local_files_only=True)
v=np.vstack(list(model.embed(['title: none | text: '+s for s in sys.argv[2:]])))
np.save('gemma300-plain-c400-000001.npy',(v/np.linalg.norm(v,axis=1,keepdims=True)).astype(np.float16))
"#;
    let encode = std::process::Command::new(std::env::var_os("KAGE_SEARCH_PYTHON").unwrap())
        .args(["-I", "-B", "-c", code])
        .arg(std::env::var_os("KAGE_SEARCH_MODEL_CACHE").unwrap())
        .args([a, b])
        .current_dir(&dir)
        .env("HF_HUB_OFFLINE", "1")
        .env("OPENBLAS_NUM_THREADS", "1")
        .status()
        .unwrap();
    assert!(encode.success());
    let meta = json!({"model":"google/embeddinggemma-300m","scope":"works","variant":"gemma300-plain-c400",
        "dim":768,"n":2,"h":([a,b].map(crate::memsearch::split::passage_id))});
    write(&dir, "gemma300-plain-c400-000001.json", &meta.to_string());
    let backend = LogReadingBackend::new(Ending::Answers("ok"));
    ask(&s, data.path(), &backend, 100000002, 13, q, false).await;
    let prompt = backend.only_prompt();
    assert!(
        prompt.contains("hybrid")
            && prompt.contains("虛構作品")
            && prompt.contains("works/one.md:3")
            && prompt.contains("單膝跪下")
            && prompt.contains("海岸 2031-04-02"),
        "{prompt}"
    );
    assert_eq!(searches(&s).len(), 1);
    let cli = crate::memsearch::command::run(
        &["--path".into(), "works".into(), q.into()],
        repo,
        Some(data.path()),
        None,
    );
    assert!(
        cli.text.contains("1. works/one.md:3") && cli.text.contains("hybrid"),
        "{cli:?}"
    );
}

#[tokio::test]
async fn automatic_recall_catch_all_group_cannot_quote_another_members_message() {
    let (mut s, data) = fixture();
    s.roles.get_mut("partner").unwrap().chat_id = -5;
    let repo = &s.agents[1].handle.repo_path;
    let mut rows =
        vec![json!({"role":"user","trace":"t13-m211","speaker":"partner","text":"ZX997 amber lighthouse old message"})];
    for i in 0..12 {
        rows.push(json!({"role":"agent","text":format!("earlier {i}")}))
    }
    write(
        repo,
        CONVERSATION_LOG.rel,
        &format!(
            "{}\n",
            rows.iter()
                .map(serde_json::Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        ),
    );
    let backend = LogReadingBackend::new(Ending::Answers("ok"));
    ask(&s, data.path(), &backend, -5, 13, "ZX997", false).await;
    let prompt = backend.only_prompt();
    assert!(
        prompt.contains("無高相關來源") && !prompt.contains("old message"),
        "{prompt}"
    );
}
