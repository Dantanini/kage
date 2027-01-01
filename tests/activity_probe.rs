//! Compare the standalone read-only probe with the retained Python interface.
use chrono::{TimeZone, Utc};
use serde_json::{Value, json};
use std::{fs, process::Command};

#[path = "../src/bin/kage-busy.rs"]
#[allow(dead_code)]
mod probe;

fn now() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 2, 0, 3, 0).unwrap()
}
fn reference(root: &std::path::Path, window: i64) -> Value {
    let output = Command::new("python3").args(["-c", r#"
import importlib.util, json, sys
from datetime import datetime, timezone
from pathlib import Path
spec=importlib.util.spec_from_file_location('original',sys.argv[1]);m=importlib.util.module_from_spec(spec);spec.loader.exec_module(m)
print(json.dumps(m.busy_reason(Path(sys.argv[2]),int(sys.argv[3]),datetime(2026,1,2,0,3,tzinfo=timezone.utc)),ensure_ascii=False))
"#, concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/family_busy.py")])
        .arg(root).arg(window.to_string()).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}
fn compare(root: &std::path::Path, window: i64) {
    assert_eq!(
        serde_json::to_value(probe::busy_reason(root, window, now())).unwrap(),
        reference(root, window)
    );
}
fn audit(root: &std::path::Path, day: &str, content: &[u8]) {
    let raw = root.join("audit/raw");
    fs::create_dir_all(&raw).unwrap();
    fs::write(raw.join(format!("{day}.jsonl")), content).unwrap();
}

#[test]
fn native_probe_matches_reference_for_boundaries_order_and_malformed_events() {
    let dir = tempfile::tempdir().unwrap();
    compare(dir.path(), 600);
    for offset in [-601, -600, -599, -90, -1, 0, 1, 59, 60, 61] {
        for kind in ["inbound", "dispatch", "reply", "other"] {
            let ts = (now() + chrono::Duration::seconds(offset))
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
            audit(
                dir.path(),
                "2026-01-02",
                format!(
                    "{}\n{{broken\n[]\nnull\n",
                    json!({"event_type":kind,"ts":ts})
                )
                .as_bytes(),
            );
            compare(dir.path(), 600);
        }
    }
    for ts in [
        "2026-01-02T00:02:00.123456789Z",
        "2026-01-02T01:02:00+01:00",
        "2026-01-02 00:02:00",
        "2026-01-02T00:02:00.123456789-01:00",
        "bad",
        "",
        "2026-01-02",
    ] {
        audit(
            dir.path(),
            "2026-01-02",
            format!("{}\n", json!({"event_type":"inbound","ts":ts})).as_bytes(),
        );
        compare(dir.path(), 600);
    }
    audit(
        dir.path(),
        "2026-01-02",
        b"{\"event_type\":\"inbound\",\"ts\":17}\n\xff\n",
    );
    audit(
        dir.path(),
        "2026-01-01",
        b"{\"event_type\":\"inbound\",\"ts\":\"2026-01-01T23:59:00Z\"}\n",
    );
    compare(dir.path(), 600);
    // The latest matching line wins, even if timestamps are out of order.
    audit(dir.path(),"2026-01-02", b"{\"event_type\":\"inbound\",\"ts\":\"2026-01-02T00:02:50Z\"}\n{\"event_type\":\"inbound\",\"ts\":\"2026-01-02T00:02:30Z\"}\n");
    compare(dir.path(), 600);
    compare(dir.path(), -1);
}

#[test]
fn inflight_priority_staleness_and_mtime_fallback_match_reference() {
    let dir = tempfile::tempdir().unwrap();
    let inflight = dir.path().join("inflight");
    fs::create_dir(&inflight).unwrap();
    fs::write(inflight.join("ignored.tmp"), b"{}").unwrap();
    compare(dir.path(), 600);
    let record = inflight.join("task.json");
    for age in [21_599, 21_600, 21_601, -60] {
        fs::write(
            &record,
            json!({"started_at": (now()-chrono::Duration::seconds(age)).to_rfc3339()}).to_string(),
        )
        .unwrap();
        compare(dir.path(), 600);
    }
    for content in ["{}", "[]", "invalid json", "{\"started_at\":false}"] {
        fs::write(&record, content).unwrap();
        for age in [60, 21_600, 25_200] {
            let stamp = std::time::SystemTime::UNIX_EPOCH
                + std::time::Duration::from_secs((now().timestamp() - age) as u64);
            fs::File::options()
                .write(true)
                .open(&record)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(stamp))
                .unwrap();
            compare(dir.path(), 600);
        }
    }
    // Recent inbound stays busy when every inflight record is stale.
    audit(
        dir.path(),
        "2026-01-02",
        b"{\"ts\":\"2026-01-02T00:02:00Z\",\"event_type\":\"inbound\"}\n",
    );
    compare(dir.path(), 600);
    fs::write(
        &record,
        json!({"started_at":now().to_rfc3339()}).to_string(),
    )
    .unwrap();
    compare(dir.path(), 600);
}

#[test]
fn cli_keeps_busy_quiet_usage_and_help_statuses() {
    let bin = env!("CARGO_BIN_EXE_kage-busy");
    let dir = tempfile::tempdir().unwrap();
    let quiet = Command::new(bin)
        .arg("--data-dir")
        .arg(dir.path())
        .output()
        .unwrap();
    assert_eq!(quiet.status.code(), Some(1));
    assert!(quiet.stdout.is_empty());
    fs::create_dir(dir.path().join("inflight")).unwrap();
    fs::write(dir.path().join("inflight/live.json"), b"{}").unwrap();
    let busy = Command::new(bin)
        .arg("--data-dir")
        .arg(dir.path())
        .args(["--window=600"])
        .output()
        .unwrap();
    assert_eq!(busy.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(busy.stdout).unwrap(),
        "inflight 有正在處理的訊息\n"
    );
    fs::remove_file(dir.path().join("inflight/live.json")).unwrap();
    let ts = (Utc::now() - chrono::Duration::seconds(90)).to_rfc3339();
    let day = Utc::now().format("%Y-%m-%d").to_string();
    audit(
        dir.path(),
        &day,
        json!({"event_type":"inbound","ts":ts})
            .to_string()
            .as_bytes(),
    );
    let path_arg = format!("--data-dir={}", dir.path().display());
    for args in [
        vec![path_arg.as_str(), "--window", "0"],
        vec!["--data-dir", dir.path().to_str().unwrap(), "--window=0"],
    ] {
        assert_eq!(
            Command::new(bin).args(args).output().unwrap().status.code(),
            Some(1)
        );
    }
    assert_eq!(
        Command::new(bin)
            .arg(&path_arg)
            .args(["--window", "600"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        Command::new(bin).arg("-h").output().unwrap().status.code(),
        Some(0)
    );
    for args in [
        vec![],
        vec!["--window", "x"],
        vec!["--unknown"],
        vec!["--data-dir"],
    ] {
        assert_eq!(
            Command::new(bin).args(args).output().unwrap().status.code(),
            Some(2)
        );
    }
    // Unknown numeric options must not be treated as the window value.
    for option in ["--random=600", "--random=0", "--random=-1"] {
        assert_eq!(
            Command::new(bin)
                .arg(&path_arg)
                .arg(option)
                .output()
                .unwrap()
                .status
                .code(),
            Some(2),
            "unknown option accepted: {option}"
        );
    }
    assert_eq!(
        Command::new(bin)
            .arg("--help")
            .output()
            .unwrap()
            .status
            .code(),
        Some(0)
    );
}
