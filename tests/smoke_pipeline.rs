//! End-to-end smoke test: spin up a fixture KAGE_V3_DATA_DIR, load config,
//! load agents, build router + reviewer + audit + dispatcher, drive a synthetic
//! inbound through the pipeline, and assert every layer fired.
//!
//! Run with: `cargo test --test smoke_pipeline`

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use kage::agents::{AgentLoader, FilesystemAgentLoader};
use kage::audit::{summarize_day, FileAuditWriter};
use kage::bot::{handle_inbound, AgentDispatcher, AgentResponse, DispatchError, InboundMessage, PipelineDecision};
use kage::config::{ConfigSource, YamlConfigSource};
use kage::reviewer::Reviewer;
use kage::router::Router;
use tempfile::TempDir;

const CONFIG_YAML: &str = r#"
version: 1
roles:
  owner: { chat_id: 100, full_access: true }
  partner: { chat_id: 200, scope: ["family"] }
agents:
  - name: finance
    repo_path: ./agents/finance
    thread_id: 12
    boundary:
      allowed_roles: [owner]
      cannot_share_with: [partner]
    routing:
      keywords: ["股票", "投資", "money"]
  - name: baby
    repo_path: ./agents/baby
    thread_id: 13
    boundary:
      allowed_roles: [owner, partner]
    routing:
      keywords: ["寶寶", "點心"]
kokoro:
  path: ./kokoro
  origin_field_required: true
routing:
  classifier_model: gpt-5-mini
  reviewer_model: o3
  fallback_agent: baby
reviewer:
  pii_patterns_file: ./reviewer/pii_patterns.yaml
audit: {}
admin:
  enabled_actions: [add_agent, status, audit_summary, clean_audit]
"#;

const PII_YAML: &str = r#"
- category: chat_id
  regex: '\b\d{9,12}\b'
  severity: block
- category: secret_word
  regex: 'classified'
  severity: block
"#;

fn write_agent_repo(root: &Path, name: &str, boundary_yaml: &str, tldr: &str) {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("boundary.yaml"), boundary_yaml).unwrap();
    fs::write(dir.join("TLDR.md"), tldr).unwrap();
}

struct Fixture {
    _data_dir: TempDir,
    data_path: std::path::PathBuf,
}

fn build_fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(root.join("config.yaml"), CONFIG_YAML).unwrap();
    fs::create_dir_all(root.join("reviewer")).unwrap();
    fs::write(root.join("reviewer/pii_patterns.yaml"), PII_YAML).unwrap();

    let agents_root = root.join("agents");
    fs::create_dir_all(&agents_root).unwrap();
    write_agent_repo(
        &agents_root,
        "finance",
        "allowed_roles: [owner]\ncannot_share_with: [partner]\n",
        "owner-only finance brief\n",
    );
    write_agent_repo(
        &agents_root,
        "baby",
        "allowed_roles: [owner, partner]\n",
        "baby brief\n",
    );

    fs::create_dir_all(root.join("audit")).unwrap();

    let path = root.to_path_buf();
    Fixture {
        _data_dir: dir,
        data_path: path,
    }
}

struct CannedDispatcher {
    text: String,
}

#[async_trait::async_trait]
impl AgentDispatcher for CannedDispatcher {
    async fn dispatch(
        &self,
        _agent: &kage::agents::LoadedAgent,
        _source_role: &str,
        _text: &str,
    ) -> Result<AgentResponse, DispatchError> {
        Ok(AgentResponse {
            text: self.text.clone(),
            actual_model: None,
        })
    }
}

#[tokio::test]
async fn smoke_owner_message_round_trips_through_full_stack() {
    let f = build_fixture();
    let cfg = YamlConfigSource::from_data_dir(&f.data_path).load().unwrap();
    let agents = FilesystemAgentLoader::new(&f.data_path, cfg.agents.clone())
        .load_all()
        .unwrap();
    let reviewer = Reviewer::from_patterns_file(&f.data_path.join(&cfg.reviewer.pii_patterns_file))
        .unwrap();
    let audit = Arc::new(FileAuditWriter::new(f.data_path.join("audit")).unwrap());
    let router = Router::new(&agents, &cfg.routing, None);
    let dispatcher = CannedDispatcher {
        text: "demo1 適合長期持有".into(),
    };

    let decision = handle_inbound(
        InboundMessage {
            chat_id: 100, // owner
            user_id: Some(100),
            thread_id: None,
            message_id: 0,
            text: "demo1 投資值得嗎".into(),
        attachments: Vec::new(),
        },
        &cfg.roles,
        &agents,
        &cfg.routing,
        &router,
        &reviewer,
        None,
        &dispatcher,
        audit.as_ref(),
        None,
        None,
        None,
        None,
    None,
    None,
        None,
    )
    .await
    .unwrap();

    match decision {
        PipelineDecision::Reply { agent, reply, .. } => {
            assert_eq!(agent, "finance");
            assert_eq!(reply, "demo1 適合長期持有");
        }
        other => panic!("expected Reply, got {other:?}"),
    }

    // Audit trail recorded every layer.
    let summary = summarize_day(&f.data_path.join("audit"), chrono::Utc::now().date_naive())
        .unwrap();
    assert_eq!(summary.by_type.get("inbound"), Some(&1));
    assert_eq!(summary.by_type.get("route"), Some(&1));
    assert_eq!(summary.by_type.get("dispatch"), Some(&1));
    assert_eq!(summary.by_type.get("review"), Some(&1));
    assert_eq!(summary.by_type.get("reply"), Some(&1));
    assert_eq!(summary.anomalies, 0);
}

#[tokio::test]
async fn smoke_partner_blocked_from_finance_writes_anomaly() {
    let f = build_fixture();
    let cfg = YamlConfigSource::from_data_dir(&f.data_path).load().unwrap();
    let agents = FilesystemAgentLoader::new(&f.data_path, cfg.agents.clone())
        .load_all()
        .unwrap();
    let reviewer = Reviewer::from_patterns_file(&f.data_path.join(&cfg.reviewer.pii_patterns_file))
        .unwrap();
    let audit = Arc::new(FileAuditWriter::new(f.data_path.join("audit")).unwrap());
    let router = Router::new(&agents, &cfg.routing, None);
    let dispatcher = CannedDispatcher {
        text: "should never reach here".into(),
    };

    let decision = handle_inbound(
        InboundMessage {
            chat_id: 200, // partner
            user_id: Some(200),
            thread_id: None,
            message_id: 0,
            text: "我想買股票".into(),
        attachments: Vec::new(),
        },
        &cfg.roles,
        &agents,
        &cfg.routing,
        &router,
        &reviewer,
        None,
        &dispatcher,
        audit.as_ref(),
        None,
        None,
        None,
        None,
    None,
    None,
        None,
    )
    .await
    .unwrap();

    match decision {
        PipelineDecision::BoundaryDenied { agent, .. } => assert_eq!(agent, "finance"),
        other => panic!("expected BoundaryDenied, got {other:?}"),
    }

    let summary = summarize_day(&f.data_path.join("audit"), chrono::Utc::now().date_naive())
        .unwrap();
    assert_eq!(summary.by_type.get("inbound"), Some(&1));
    assert_eq!(summary.by_type.get("route"), Some(&1));
    assert_eq!(summary.by_type.get("dispatch"), None);
    assert!(summary.anomalies >= 1);
}

#[tokio::test]
async fn smoke_pii_in_reply_is_blocked_and_audited() {
    let f = build_fixture();
    let cfg = YamlConfigSource::from_data_dir(&f.data_path).load().unwrap();
    let agents = FilesystemAgentLoader::new(&f.data_path, cfg.agents.clone())
        .load_all()
        .unwrap();
    let reviewer = Reviewer::from_patterns_file(&f.data_path.join(&cfg.reviewer.pii_patterns_file))
        .unwrap();
    let audit = Arc::new(FileAuditWriter::new(f.data_path.join("audit")).unwrap());
    let router = Router::new(&agents, &cfg.routing, None);
    // Agent leaks a chat_id-shaped number → reviewer blocks.
    let dispatcher = CannedDispatcher {
        text: "owner 的 id 是 100000001".into(),
    };

    let decision = handle_inbound(
        InboundMessage {
            chat_id: 100,
            user_id: Some(100),
            thread_id: None,
            message_id: 0,
            text: "問你個事".into(),
        attachments: Vec::new(),
        },
        &cfg.roles,
        &agents,
        &cfg.routing,
        &router,
        &reviewer,
        None,
        &dispatcher,
        audit.as_ref(),
        None,
        None,
        None,
        None,
    None,
    None,
        None,
    )
    .await
    .unwrap();

    // Post-R20.6 batch path: 2 dispatch attempts on Block → BlockedAfterRetry.
    match decision {
        PipelineDecision::Blocked { reasons, .. }
        | PipelineDecision::BlockedAfterRetry { reasons, .. } => {
            assert!(reasons.iter().any(|r| r.contains("chat_id")));
        }
        other => panic!("expected Blocked or BlockedAfterRetry, got {other:?}"),
    }

    let summary = summarize_day(&f.data_path.join("audit"), chrono::Utc::now().date_naive())
        .unwrap();
    // Post-R20.6: retry loop runs reviewer up to MAX_ATTEMPTS_BATCH times (2).
    assert!(summary.by_type.get("review").copied().unwrap_or(0) >= 1);
    assert!(summary.anomalies >= 1);
    assert_eq!(summary.by_type.get("reply"), None);
}

#[tokio::test]
async fn smoke_unknown_chat_silently_refused() {
    let f = build_fixture();
    let cfg = YamlConfigSource::from_data_dir(&f.data_path).load().unwrap();
    let agents = FilesystemAgentLoader::new(&f.data_path, cfg.agents.clone())
        .load_all()
        .unwrap();
    let reviewer = Reviewer::from_patterns_file(&f.data_path.join(&cfg.reviewer.pii_patterns_file))
        .unwrap();
    let audit = Arc::new(FileAuditWriter::new(f.data_path.join("audit")).unwrap());
    let router = Router::new(&agents, &cfg.routing, None);
    let dispatcher = CannedDispatcher {
        text: "no".into(),
    };

    let decision = handle_inbound(
        InboundMessage {
            chat_id: 99999, // not in roles
            user_id: Some(99999),
            thread_id: None,
            message_id: 0,
            text: "hi".into(),
        attachments: Vec::new(),
        },
        &cfg.roles,
        &agents,
        &cfg.routing,
        &router,
        &reviewer,
        None,
        &dispatcher,
        audit.as_ref(),
        None,
        None,
        None,
        None,
    None,
    None,
        None,
    )
    .await
    .unwrap();

    assert!(matches!(decision, PipelineDecision::UnknownChat { .. }));
    let _ = HashMap::<String, usize>::new(); // silence unused import warn-in-some-versions
}
