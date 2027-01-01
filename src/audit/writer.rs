//! Thread-safe append-only writer for audit events.
//!
//! One JSONL file per UTC day under `<audit_dir>/raw/YYYY-MM-DD.jsonl`.
//! Append-only — no rotation, no deletion. Only `/admin → 清理 audit`
//! (R14) is permitted to wipe; see [`crate::audit::retention`].

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::EventType;

/// One audit event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEvent {
    /// Event timestamp (UTC).
    pub ts: DateTime<Utc>,
    /// Event category.
    pub event_type: EventType,
    /// Agent involved, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Source role, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_role: Option<String>,
    /// Free-form payload (router decision, tool args, verdict details, etc.).
    pub data: serde_json::Value,
}

impl AuditEvent {
    /// Convenience constructor with `ts = now`.
    pub fn now(event_type: EventType, data: serde_json::Value) -> Self {
        Self {
            ts: Utc::now(),
            event_type,
            agent: None,
            source_role: None,
            data,
        }
    }
}

/// Anything that can record audit events.
pub trait AuditSink: Send + Sync {
    /// Append one event. MUST be durable on return.
    fn append(&self, event: &AuditEvent) -> io::Result<()>;
}

/// Default file-backed writer. Serializes concurrent writes via internal mutex.
pub struct FileAuditWriter {
    audit_dir: PathBuf,
    lock: Mutex<()>,
}

impl FileAuditWriter {
    /// Build a writer for `audit_dir`. Ensures `<audit_dir>/raw/` exists.
    pub fn new(audit_dir: impl Into<PathBuf>) -> io::Result<Self> {
        let audit_dir = audit_dir.into();
        fs::create_dir_all(audit_dir.join("raw"))?;
        Ok(Self {
            audit_dir,
            lock: Mutex::new(()),
        })
    }

    /// Path to the JSONL file for a given UTC date.
    pub fn raw_path_for(&self, ts: DateTime<Utc>) -> PathBuf {
        let date = ts.format("%Y-%m-%d").to_string();
        self.audit_dir.join("raw").join(format!("{date}.jsonl"))
    }

    fn open_append(&self, path: &std::path::Path) -> io::Result<File> {
        OpenOptions::new().create(true).append(true).open(path)
    }
}

impl AuditSink for FileAuditWriter {
    fn append(&self, event: &AuditEvent) -> io::Result<()> {
        let mut value = serde_json::to_value(event)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        crate::trace::stamp(&mut value);
        let line = serde_json::to_string(&value)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let path = self.raw_path_for(event.ts);
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut f = self.open_append(&path)?;
        writeln!(f, "{line}")?;
        f.sync_data()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::fs;
    use tempfile::TempDir;

    fn read_lines(path: &std::path::Path) -> Vec<String> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|s| s.to_string())
            .collect()
    }

    #[test]
    fn append_writes_jsonl_line() {
        let dir = TempDir::new().unwrap();
        let writer = FileAuditWriter::new(dir.path()).unwrap();
        let event = AuditEvent {
            ts: Utc.with_ymd_and_hms(2026, 5, 12, 10, 30, 0).unwrap(),
            event_type: EventType::Inbound,
            agent: Some("finance".into()),
            source_role: Some("owner".into()),
            data: serde_json::json!({"text": "hi"}),
        };
        writer.append(&event).unwrap();

        let path = writer.raw_path_for(event.ts);
        let lines = read_lines(&path);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("\"event_type\":\"inbound\""));
        assert!(lines[0].contains("\"agent\":\"finance\""));
    }

    #[tokio::test]
    async fn append_inside_a_turn_carries_its_trace() {
        let dir = TempDir::new().unwrap();
        let writer = FileAuditWriter::new(dir.path()).unwrap();
        let ts = Utc.with_ymd_and_hms(2026, 5, 12, 10, 30, 0).unwrap();
        let ev = |n: i64| AuditEvent {
            ts,
            event_type: EventType::Inbound,
            agent: None,
            source_role: None,
            data: serde_json::json!({"n": n}),
        };
        writer.append(&ev(0)).unwrap();
        let id = crate::trace::TraceId::for_message(-100, Some(2), 10255);
        crate::trace::scope(id, async { writer.append(&ev(1)).unwrap() }).await;

        let lines = read_lines(&writer.raw_path_for(ts));
        let outside: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        let inside: serde_json::Value = serde_json::from_str(&lines[1]).unwrap();
        assert!(outside.get("trace").is_none(), "no turn, no number");
        assert_eq!(inside["trace"], "t2-m10255");
        // The line must still read back as an AuditEvent (summary.rs does).
        let back: AuditEvent = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(back.data["n"], 1);
    }

    #[test]
    fn multiple_appends_same_day_one_file() {
        let dir = TempDir::new().unwrap();
        let writer = FileAuditWriter::new(dir.path()).unwrap();
        let ts = Utc.with_ymd_and_hms(2026, 5, 12, 10, 30, 0).unwrap();
        for i in 0..3 {
            writer
                .append(&AuditEvent {
                    ts,
                    event_type: EventType::Reply,
                    agent: None,
                    source_role: None,
                    data: serde_json::json!({"i": i}),
                })
                .unwrap();
        }
        let lines = read_lines(&writer.raw_path_for(ts));
        assert_eq!(lines.len(), 3);
    }

    #[test]
    fn different_days_different_files() {
        let dir = TempDir::new().unwrap();
        let writer = FileAuditWriter::new(dir.path()).unwrap();
        let day1 = Utc.with_ymd_and_hms(2026, 5, 12, 10, 0, 0).unwrap();
        let day2 = Utc.with_ymd_and_hms(2026, 5, 13, 10, 0, 0).unwrap();
        writer
            .append(&AuditEvent {
                ts: day1,
                event_type: EventType::Reply,
                agent: None,
                source_role: None,
                data: serde_json::json!({"d": 1}),
            })
            .unwrap();
        writer
            .append(&AuditEvent {
                ts: day2,
                event_type: EventType::Reply,
                agent: None,
                source_role: None,
                data: serde_json::json!({"d": 2}),
            })
            .unwrap();

        assert_ne!(writer.raw_path_for(day1), writer.raw_path_for(day2));
        assert_eq!(read_lines(&writer.raw_path_for(day1)).len(), 1);
        assert_eq!(read_lines(&writer.raw_path_for(day2)).len(), 1);
    }

    #[test]
    fn raw_dir_created_on_construction() {
        let dir = TempDir::new().unwrap();
        FileAuditWriter::new(dir.path()).unwrap();
        assert!(dir.path().join("raw").is_dir());
    }

    #[test]
    fn skip_none_fields_omitted_from_json() {
        let dir = TempDir::new().unwrap();
        let writer = FileAuditWriter::new(dir.path()).unwrap();
        let ts = Utc.with_ymd_and_hms(2026, 5, 12, 10, 30, 0).unwrap();
        writer
            .append(&AuditEvent {
                ts,
                event_type: EventType::Anomaly,
                agent: None,
                source_role: None,
                data: serde_json::json!({"why": "test"}),
            })
            .unwrap();
        let line = &read_lines(&writer.raw_path_for(ts))[0];
        assert!(!line.contains("\"agent\""));
        assert!(!line.contains("\"source_role\""));
    }

    #[test]
    fn concurrent_appends_serialize_cleanly() {
        use std::sync::Arc;
        use std::thread;
        let dir = TempDir::new().unwrap();
        let writer = Arc::new(FileAuditWriter::new(dir.path()).unwrap());
        let ts = Utc.with_ymd_and_hms(2026, 5, 12, 10, 0, 0).unwrap();

        let mut handles = vec![];
        for i in 0..10 {
            let w = writer.clone();
            handles.push(thread::spawn(move || {
                w.append(&AuditEvent {
                    ts,
                    event_type: EventType::ToolCall,
                    agent: None,
                    source_role: None,
                    data: serde_json::json!({"i": i}),
                })
                .unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(read_lines(&writer.raw_path_for(ts)).len(), 10);
    }
}
