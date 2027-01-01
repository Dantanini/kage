//! Public preview smoke test. No Telegram transport or model credentials.
#![cfg(target_os = "linux")]

use kage::agents::{AgentLoader, FilesystemAgentLoader};
use kage::audit::FileAuditWriter;
use kage::bot::{
    AgentDispatcher, ClaudeCliDispatcher, EffortLevel, InboundMessage, MockDispatcher,
    PipelineDecision, handle_inbound,
};
use kage::config::{ConfigSource, YamlConfigSource};
use kage::reviewer::{ReviewRequest, Reviewer, Verdict};
use kage::router::Router;
use std::process::Command;

#[tokio::test]
async fn first_run() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("demo");
    let generate = r#"
import runpy, sys
from pathlib import Path
runpy.run_path("examples/first_run.py")["create"](Path(sys.argv[1]), (-1007000, 801, 23), None)
"#;
    assert!(
        Command::new("python3")
            .args(["-I", "-c", generate])
            .arg(&data)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .status()
            .expect("install python3 for the preview")
            .success()
    );
    let cfg = YamlConfigSource::from_data_dir(&data).load().unwrap();
    let agents = FilesystemAgentLoader::new(&data, cfg.agents.clone())
        .load_all()
        .unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].thread_id, 23);
    let reviewer =
        Reviewer::from_patterns_file(&data.join(&cfg.reviewer.pii_patterns_file)).unwrap();
    let audit = FileAuditWriter::new(data.join("audit")).unwrap();
    let router = Router::new(&agents, &cfg.routing, None);
    let use_fixture = std::env::var("KAGE_DEMO_FIXTURE").as_deref() == Ok("1");
    let dispatcher: Box<dyn AgentDispatcher> = if use_fixture {
        let demo = ClaudeCliDispatcher::new().with_binary(data.join("demo-reply"));
        let stream = demo
            .dispatch_streaming(&agents[0], "owner", "hello", EffortLevel::default())
            .await
            .unwrap();
        assert_eq!(
            stream.collect_response("supervisor").await.unwrap().text,
            "Demo received"
        );
        Box::new(demo)
    } else {
        Box::new(MockDispatcher::returning("Demo received"))
    };
    for user in [802, 801] {
        let result = handle_inbound(
            InboundMessage {
                chat_id: -1007000,
                user_id: Some(user),
                thread_id: Some(23),
                message_id: 1,
                text: "Hello".into(),
                attachments: vec![],
            },
            &cfg.roles,
            &agents,
            &cfg.routing,
            &router,
            &reviewer,
            None,
            dispatcher.as_ref(),
            &audit,
            None,
            Some(&data),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        if user == 802 {
            assert!(matches!(result, PipelineDecision::UnknownChat { .. }));
        } else if let PipelineDecision::Reply { agent, reply, .. } = result {
            assert_eq!(agent, "supervisor");
            assert_eq!(reply, "Demo received");
        } else {
            panic!("expected a reply in the registered topic");
        }
    }
    assert_eq!(
        reviewer
            .review(&ReviewRequest {
                text: "DEMO_PRIVATE_MARKER",
                agent: &agents[0],
                destination_role: "owner",
            })
            .verdict,
        Verdict::Block
    );
    println!("Hello -> supervisor -> Demo received");
}
