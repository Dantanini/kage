//! Real process restarts over a temporary undo store. No bot, calendar or
//! scheduler is started, and no production credentials or data are read.

use chrono::{DateTime, Utc};
use kage::cron::linked::{load_undo, push_undo, take_undo, undo_data, undo_from_data, Restore};
use kage::cron::Schedule;
use std::path::PathBuf;
use std::process::Command;

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-23T15:00:00Z").unwrap().with_timezone(&Utc)
}

fn restore(name: &str) -> Restore {
    Restore { name: name.into(), schedule: Schedule::OnceAt("2026-10-26T09:00:00+08:00".into()), enabled: true }
}

#[test]
fn undo_ids_and_consumption_survive_real_process_restarts() {
    let dir = tempfile::tempdir().unwrap();
    for phase in ["create", "restart", "verify"] {
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "undo_restart_child", "--nocapture"])
            .env("KAGE_UNDO_TEST_ROOT", dir.path())
            .env("KAGE_UNDO_TEST_PHASE", phase)
            .status().unwrap();
        assert!(status.success(), "isolated child phase {phase} failed: {status}");
    }
}

#[test]
fn undo_restart_child() {
    let Some(root) = std::env::var_os("KAGE_UNDO_TEST_ROOT") else { return };
    let root = PathBuf::from(root);
    let phase = std::env::var("KAGE_UNDO_TEST_PHASE").unwrap();
    let ids_path = root.join("test-ids.json");
    if phase == "create" {
        let a = push_undo(&root, vec![restore("activity-a")], now()).unwrap();
        let b = push_undo(&root, vec![restore("activity-b")], now()).unwrap();
        assert_ne!(a, b);
        assert_eq!(take_undo(&root, &a, now()).unwrap().unwrap().restores[0].name, "activity-a");
        std::fs::write(ids_path, serde_json::to_vec(&[a, b]).unwrap()).unwrap();
        return;
    }
    let mut ids: Vec<String> = serde_json::from_slice(&std::fs::read(&ids_path).unwrap()).unwrap();
    assert!(take_undo(&root, &ids[0], now()).unwrap().is_none(), "used claim survives restart");
    if phase == "restart" {
        let callback_id = undo_from_data(&undo_data(&ids[1])).unwrap();
        let b = take_undo(&root, &callback_id, now()).unwrap().unwrap();
        assert_eq!(b.restores[0].name, "activity-b", "persisted callback keeps its target");
        assert!(take_undo(&root, &callback_id, now()).unwrap().is_none());
        let c = push_undo(&root, vec![restore("activity-c")], now()).unwrap();
        assert!(!ids.contains(&c), "same timestamp after restart cannot reuse an id");
        ids.push(c);
        std::fs::write(ids_path, serde_json::to_vec(&ids).unwrap()).unwrap();
    } else {
        assert_eq!(phase, "verify");
        assert!(take_undo(&root, &ids[1], now()).unwrap().is_none());
        assert_eq!(load_undo(&root).unwrap().len(), 3);
        assert_eq!(take_undo(&root, &ids[2], now()).unwrap().unwrap().restores[0].name, "activity-c");
        assert!(take_undo(&root, &ids[2], now()).unwrap().is_none());
    }
}
