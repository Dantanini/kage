//! Account-free demonstration. The driver and its on-disk checkpoint are real.
//! A local fixture replaces the model, clock, verifier command and report transport.
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kage::bot::quota::QuotaSnapshot;
use kage::cron::runs::RunTrigger;
use kage::cron::worklist::{
    ItemStatus, StopReason, VerifyResult, WorkItem, WorklistEnv, WorklistFile, WorklistSpec,
    run_worklist,
};
use std::{fs, path::Path, sync::Mutex};
use tokio::sync::Notify;

#[derive(Default)]
struct Local<'a> {
    out: &'a str,
    pause: Option<&'a Notify>,
    calls: Mutex<Vec<String>>,
    reports: Mutex<Vec<String>>,
}

#[async_trait]
impl WorklistEnv for Local<'_> {
    async fn dispatch(&self, item: &WorkItem, prompt: &str) -> Result<String, String> {
        if item.id == "guide" && item.attempts == 1 {
            if let Some(pause) = self.pause {
                assert!(prompt.contains("missing guide.md"));
                pause.notify_one();
                return std::future::pending().await;
            }
        }
        self.calls.lock().unwrap().push(item.id.clone());
        let dir = Path::new(self.out);
        match item.id.as_str() {
            "notes" => fs::write(dir.join("notes.md"), "Release notes").unwrap(),
            "guide" => {
                // Simulate a responder claiming success without producing the file.
                if item.attempts == 2 {
                    assert!(prompt.contains("missing guide.md"));
                }
            }
            "index" => {
                let mut files: Vec<_> = fs::read_dir(dir)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect();
                files.sort();
                fs::write(dir.join("index.txt"), files.join("\n")).unwrap();
            }
            _ => panic!("unexpected task"),
        }
        println!("reply {}: done", item.id);
        Ok("done".into())
    }

    async fn verify(&self, item: &WorkItem) -> VerifyResult {
        let (name, expected) = match item.id.as_str() {
            "notes" => ("notes.md", "Release notes"),
            "guide" => ("guide.md", "User guide"),
            "index" => ("index.txt", "notes.md"),
            _ => panic!("unexpected task"),
        };
        let status = match fs::read_to_string(Path::new(self.out).join(name)) {
            Ok(content) => {
                assert_eq!(content, expected);
                "ok"
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => "missing",
            Err(e) => panic!("{e}"),
        };
        println!("check {} {} {}", item.attempts + 1, status, name);
        VerifyResult {
            exit: Some(i32::from(status != "ok")),
            output: format!("{status} {name}"),
        }
    }

    fn quota(&self) -> Option<QuotaSnapshot> {
        None
    }
    fn now(&self) -> DateTime<Utc> {
        "2026-01-01T02:00:00Z".parse().unwrap()
    }
    fn trigger(&self) -> RunTrigger {
        RunTrigger::Manual
    }
    async fn sleep_until(&self, t: DateTime<Utc>) {
        assert!(t <= self.now());
    }
    async fn send_report(&self, text: &str) -> bool {
        self.reports.lock().unwrap().push(text.into());
        true
    }
}

#[tokio::test]
async fn resume_after_missing_output() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("list.json");
    let out = temp.path().join("files");
    fs::create_dir(&out).unwrap();
    let out = out.to_str().unwrap();
    let list: WorklistFile = serde_json::from_value(serde_json::json!({
        "items": [
            {"id":"notes", "title":"Release notes", "spec":"Write notes.md", "verify":"test -s notes.md"},
            {"id":"guide", "title":"Guide", "spec":"Write guide.md", "verify":"test -s guide.md"},
            {"id":"index", "title":"Index", "spec":"List delivered files", "verify":"test -s index.txt"}
        ]
    })).unwrap();
    list.save(&file).unwrap();
    let spec = WorklistSpec {
        file: "list.json".into(),
        deadline: Some("12:00".into()),
        max_retries: Some(2),
        workdir: None,
    };
    {
        let pause = Notify::new();
        let first = Local {
            out,
            pause: Some(&pause),
            ..Default::default()
        };
        // Drop the first driver while dispatch is suspended after the first failed check.
        tokio::select! {
            result = run_worklist("demo", &file, &spec, &first) => panic!("{result:?}"),
            _ = pause.notified() => {}
        }
        assert_eq!(*first.calls.lock().unwrap(), ["notes", "guide"]);
        assert!(first.reports.lock().unwrap().is_empty());
    }
    let saved = WorklistFile::load(&file).unwrap();
    assert!(saved.needs_resume());
    assert_eq!(saved.items[0].status, ItemStatus::Done);
    assert_eq!(saved.items[1].status, ItemStatus::Running);
    assert_eq!(saved.items[1].attempts, 1);
    assert_eq!(saved.items[2].status, ItemStatus::Todo);
    println!(
        "interrupted | saved failed checks={} | resume {}",
        saved.items[1].attempts, saved.items[1].id
    );

    let second = Local {
        out,
        ..Default::default()
    };
    let result = run_worklist("demo", &file, &spec, &second).await;
    assert_eq!(result.error, None);
    assert_eq!(result.stop, Some(StopReason::Finished));
    assert!(result.blocked_items && result.reported);
    assert_eq!(*second.calls.lock().unwrap(), ["guide", "guide", "index"]);
    let end = WorklistFile::load(&file).unwrap();
    assert_eq!(end.run.deadline, saved.run.deadline);
    assert!(!end.needs_resume());
    assert_eq!(end.items[0].status, ItemStatus::Done);
    assert_eq!(end.items[1].status, ItemStatus::Blocked);
    assert_eq!(end.items[1].attempts, 3);
    assert_eq!(end.items[2].status, ItemStatus::Done);
    let reports = second.reports.lock().unwrap();
    assert_eq!(reports.len(), 1);
    assert!(reports[0].contains("2／3"));
    println!(
        "checkpoint | deadline unchanged | reports {}",
        reports.len()
    );
    for item in end.items {
        println!(
            "final {} {:?} failures={}",
            item.id, item.status, item.attempts
        );
    }
}
