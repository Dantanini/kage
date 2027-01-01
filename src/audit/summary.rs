//! Read-only daily audit summary.
//!
//! Counts events by type / agent for a single day. Used by `/admin → status`
//! and the optional daily digest. Never modifies the audit dir.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;

use chrono::NaiveDate;

use super::writer::AuditEvent;
use super::EventType;

/// Aggregated summary for one day.
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct DaySummary {
    /// Date being summarised.
    pub date: String,
    /// Total events.
    pub total: usize,
    /// Counts keyed by event type (snake_case).
    pub by_type: HashMap<String, usize>,
    /// Counts keyed by agent name (skips events with no agent).
    pub by_agent: HashMap<String, usize>,
    /// Anomaly count (convenience — also in `by_type`).
    pub anomalies: usize,
}

/// Summarise the JSONL log for `date` under `<audit_dir>/raw/`.
/// Missing file → empty summary (zero events).
pub fn summarize_day(audit_dir: &Path, date: NaiveDate) -> io::Result<DaySummary> {
    let path = audit_dir
        .join("raw")
        .join(format!("{}.jsonl", date.format("%Y-%m-%d")));
    let mut summary = DaySummary {
        date: date.format("%Y-%m-%d").to_string(),
        ..Default::default()
    };
    if !path.exists() {
        return Ok(summary);
    }

    let raw = fs::read_to_string(&path)?;
    for (line_no, line) in raw.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let event: AuditEvent = serde_json::from_str(line).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}:{}: {e}", path.display(), line_no + 1),
            )
        })?;
        summary.total += 1;
        let type_key = event_type_key(event.event_type);
        *summary.by_type.entry(type_key).or_insert(0) += 1;
        if let Some(agent) = event.agent {
            *summary.by_agent.entry(agent).or_insert(0) += 1;
        }
        if matches!(event.event_type, EventType::Anomaly) {
            summary.anomalies += 1;
        }
    }
    Ok(summary)
}

fn event_type_key(t: EventType) -> String {
    serde_json::to_value(t)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| "unknown".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::writer::{AuditEvent, FileAuditWriter, AuditSink};
    use chrono::{TimeZone, Utc};
    use tempfile::TempDir;

    #[test]
    fn missing_file_returns_zero_summary() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("raw")).unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 5, 12).unwrap();
        let s = summarize_day(dir.path(), date).unwrap();
        assert_eq!(s.total, 0);
        assert_eq!(s.date, "2026-05-12");
    }

    #[test]
    fn counts_events_by_type_and_agent() {
        let dir = TempDir::new().unwrap();
        let writer = FileAuditWriter::new(dir.path()).unwrap();
        let ts = Utc.with_ymd_and_hms(2026, 5, 12, 10, 0, 0).unwrap();
        for et in [EventType::Inbound, EventType::Reply, EventType::Reply] {
            writer
                .append(&AuditEvent {
                    ts,
                    event_type: et,
                    agent: Some("finance".into()),
                    source_role: None,
                    data: serde_json::json!({}),
                })
                .unwrap();
        }
        writer
            .append(&AuditEvent {
                ts,
                event_type: EventType::Anomaly,
                agent: Some("baby".into()),
                source_role: None,
                data: serde_json::json!({}),
            })
            .unwrap();

        let date = NaiveDate::from_ymd_opt(2026, 5, 12).unwrap();
        let s = summarize_day(dir.path(), date).unwrap();
        assert_eq!(s.total, 4);
        assert_eq!(s.by_type.get("reply"), Some(&2));
        assert_eq!(s.by_type.get("inbound"), Some(&1));
        assert_eq!(s.by_type.get("anomaly"), Some(&1));
        assert_eq!(s.by_agent.get("finance"), Some(&3));
        assert_eq!(s.by_agent.get("baby"), Some(&1));
        assert_eq!(s.anomalies, 1);
    }

    #[test]
    fn malformed_line_errors_with_path() {
        let dir = TempDir::new().unwrap();
        let raw = dir.path().join("raw");
        fs::create_dir_all(&raw).unwrap();
        let path = raw.join("2026-05-12.jsonl");
        fs::write(&path, "{not valid json}\n").unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 5, 12).unwrap();
        let err = summarize_day(dir.path(), date).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("2026-05-12.jsonl"));
    }

    #[test]
    fn skips_blank_lines() {
        let dir = TempDir::new().unwrap();
        let raw = dir.path().join("raw");
        fs::create_dir_all(&raw).unwrap();
        let path = raw.join("2026-05-12.jsonl");
        let event = AuditEvent {
            ts: Utc.with_ymd_and_hms(2026, 5, 12, 10, 0, 0).unwrap(),
            event_type: EventType::Reply,
            agent: None,
            source_role: None,
            data: serde_json::json!({}),
        };
        let line = serde_json::to_string(&event).unwrap();
        fs::write(&path, format!("{line}\n\n{line}\n")).unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 5, 12).unwrap();
        let s = summarize_day(dir.path(), date).unwrap();
        assert_eq!(s.total, 2);
    }
}
